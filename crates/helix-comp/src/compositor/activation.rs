//! Whether an activation takes focus (helixdesktop/spec
//! `contracts/wayland/README.md`, "Windows wanting attention";
//! helixdesktop/desktop#119, #327). As mutter's user-time rule, not a
//! fixed lifetime:
//!
//! - A token is granted when it is made if the shell made it (launches,
//!   notification actions, the dock) or if it carries the serial of the
//!   seat's latest press and was asked for, from a surface of its own, by
//!   the client that press went to.
//! - A granted token then stays good until the user interacts with some
//!   other app: a key or button press, or a touch, in a surface of a
//!   client that is neither the one that made the token (the shell, for
//!   its launches) nor the one whose window is activated (the launched
//!   app). Within Xwayland's client, X11 apps are told apart by their
//!   process (`_NET_WM_PID`) where it is known.
//! - Two minutes is the most any token lasts ([`MAX_AGE`]).
//! - The app with the focused window may activate another window of its
//!   own without a good token (Chromium and Electron moving between their
//!   windows; X11's `_NET_ACTIVE_WINDOW` from the focused window).
//! - A drop is a user interaction with the app that takes it (#329): the
//!   app that took a drag's drop (Wayland or XDND) may activate a window
//!   of its own within [`DROP_GRANT`] of it, whatever token it has (one
//!   naming the drag's `enter` serial, its last press or no serial, an
//!   X11 `_NET_ACTIVE_WINDOW` or startup id). That ends at its first
//!   activation, or at the next press anywhere. Helix doesn't focus the
//!   drop target by itself.
//!
//! Anything else makes the window want attention, and the refusal is
//! logged at INFO with its reason and the window's app id.
//!
//! `HELIX_ACTIVATION_CLOCK_SCALE` (tests) makes token ages run that many
//! times faster than real time.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use smithay::reexports::wayland_server::backend::ClientId;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::Resource;
use smithay::wayland::xdg_activation::{XdgActivationToken, XdgActivationTokenData};

use super::window::Window;
use super::Helix;

/// The most a token lasts, however little the user did since.
pub const MAX_AGE: Duration = Duration::from_secs(120);

/// How long after a drop the app that took it may activate its window
/// (#329).
pub const DROP_GRANT: Duration = Duration::from_secs(5);

/// How many times faster than real time token ages run
/// (`HELIX_ACTIVATION_CLOCK_SCALE`, for tests; 1 otherwise).
fn clock_scale() -> u32 {
    static SCALE: OnceLock<u32> = OnceLock::new();
    *SCALE.get_or_init(|| std::env::var("HELIX_ACTIVATION_CLOCK_SCALE").ok().and_then(|v| v.parse().ok()).filter(|s| *s > 0).unwrap_or(1))
}

/// How old something made at `since` is, on the activation clock.
pub fn age(since: Instant) -> Duration {
    since.elapsed().checked_mul(clock_scale()).unwrap_or(Duration::MAX)
}

/// Why an activation does not take focus.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The request carried no token (`gtk_surface1.present`, an X11
    /// window without a startup id).
    NoToken,
    /// Not a token Helix made, or one already used.
    Unknown,
    /// Older than [`MAX_AGE`] (its age).
    Expired(Duration),
    /// The user pressed in another app's window after the token was made.
    InteractedElsewhere,
    /// A client's token not for the seat's latest press, or not by the
    /// client that press went to.
    NotLatestPress,
    /// A client's token asked for from another client's surface.
    OtherClientsSurface,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoToken => f.write_str("no token"),
            Self::Unknown => f.write_str("unknown or used token"),
            Self::Expired(age) => write!(f, "expired ({:.1} s old)", age.as_secs_f64()),
            Self::InteractedElsewhere => f.write_str("the user interacted with another app since the token was made"),
            Self::NotLatestPress => f.write_str("not for the user's latest press"),
            Self::OtherClientsSurface => f.write_str("asked for from another client's surface"),
        }
    }
}

/// What came of an activation (for `helixctl`'s request log).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Activated {
    Granted,
    /// Its token refused, but the focused app's own window.
    OwnWindow(Refusal),
    /// Its token refused, but soon after a drop on its app.
    AfterDrop(Refusal),
    /// Refused: the window wants attention.
    Refused(Refusal),
}

/// The app a surface (a press's focus, a window) belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Owner<C> {
    Wayland(C),
    /// Xwayland's client, and the X11 window's process if known.
    X11(C, Option<u32>),
}

impl<C: PartialEq> Owner<C> {
    fn client(&self) -> &C {
        match self {
            Self::Wayland(c) | Self::X11(c, _) => c,
        }
    }

    /// Whether `self` may be the same app as `other`: the same client and,
    /// for X11 windows, the same process unless one is unknown.
    pub fn maybe_same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Wayland(a), Self::Wayland(b)) => a == b,
            (Self::X11(a, p), Self::X11(b, q)) => a == b && (p.is_none() || q.is_none() || p == q),
            _ => false,
        }
    }

    /// Whether `self` surely is the same app as `other`: the same client
    /// and, for X11 windows, the same known process.
    pub fn surely_same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Wayland(a), Self::Wayland(b)) => a == b,
            (Self::X11(a, Some(p)), Self::X11(b, Some(q))) => a == b && p == q,
            _ => false,
        }
    }
}

/// The latest press each app got (a key or button press, or a touch
/// down), for [`verdict`]. Presses older than [`MAX_AGE`] are forgotten.
#[derive(Debug)]
pub struct Presses<C> {
    latest: Vec<(Owner<C>, Instant)>,
}

impl<C> Default for Presses<C> {
    fn default() -> Self {
        Self { latest: Vec::new() }
    }
}

impl<C: PartialEq> Presses<C> {
    /// A press went to `owner` at `at`.
    pub fn note(&mut self, owner: Owner<C>, at: Instant) {
        self.latest.retain(|(o, t)| *o != owner && age(*t) < MAX_AGE);
        self.latest.push((owner, at));
    }

    /// Whether, after `issued`, a press went to an app that is neither
    /// the token's maker (`issuer`) nor the activated window's (`target`;
    /// unknown: any app other than the maker counts).
    fn elsewhere_since(&self, issued: Instant, issuer: Option<&C>, target: Option<&Owner<C>>) -> bool {
        self.latest.iter().any(|(owner, at)| *at > issued && issuer != Some(owner.client()) && !target.is_some_and(|t| t.maybe_same(owner)))
    }
}

/// Whether a token takes focus now: `made` is what was decided when it
/// was made ([`token_for_input`]); `issued` when that was, `age` its age
/// now; `issuer` the client that made it; `target` the app whose window
/// it activates.
pub fn verdict<C: PartialEq>(made: Result<(), Refusal>, issued: Instant, age: Duration, issuer: Option<&C>, target: Option<&Owner<C>>, presses: &Presses<C>) -> Result<(), Refusal> {
    made?;
    if age >= MAX_AGE {
        return Err(Refusal::Expired(age));
    }
    if presses.elsewhere_since(issued, issuer, target) {
        return Err(Refusal::InteractedElsewhere);
    }
    Ok(())
}

/// A drag dropped on an app that took it (`wl_data_device` or XDND).
#[derive(Debug)]
pub struct Dropped {
    /// The app.
    pub owner: Owner<ClientId>,
    /// The window it was dropped on, if known.
    pub window: Option<Window>,
    /// When.
    pub at: Instant,
}

/// For an activation of a window of `target` after a drop on `dropped`'s
/// app, now `age` old: `None` if the window isn't that app's (nor the
/// very window dropped on, `same_window`), else whether the drop is
/// recent enough to grant it.
fn drop_grants<C: PartialEq>(dropped: &Owner<C>, age: Duration, target: Option<&Owner<C>>, same_window: bool) -> Option<bool> {
    (same_window || target.is_some_and(|t| dropped.surely_same(t))).then_some(age < DROP_GRANT)
}

/// What was decided of a token when it was made (kept in the token's user
/// data; tokens the compositor makes itself have none and are granted).
pub struct Made(pub Result<(), Refusal>);

fn made(data: &XdgActivationTokenData) -> Result<(), Refusal> {
    data.user_data.get::<Made>().map_or(Ok(()), |m| m.0.clone())
}

/// Whether a client's new token is for a real user interaction: the
/// shell's (Helix's privileged client), or one carrying the serial of the
/// seat's latest press (`last_press`), asked for by the client that press
/// went to, from a surface of its own (as mutter checks; GTK 3 dialogs ask
/// with serial 0 and no surface).
pub(super) fn token_for_input(data: &XdgActivationTokenData, privileged: bool, last_press: Option<&(smithay::utils::Serial, ClientId)>) -> Result<(), Refusal> {
    if privileged {
        return Ok(());
    }
    let (Some((serial, _)), Some(surface), Some(client), Some((pressed, pressed_client))) = (&data.serial, &data.surface, &data.client_id, last_press) else { return Err(Refusal::NotLatestPress) };
    if serial != pressed || client != pressed_client {
        return Err(Refusal::NotLatestPress);
    }
    if !surface.client().is_some_and(|c| c.id() == *client) {
        return Err(Refusal::OtherClientsSurface);
    }
    Ok(())
}

impl Helix {
    /// The app `surface` belongs to.
    pub(super) fn owner_of(&self, surface: &WlSurface) -> Option<Owner<ClientId>> {
        let client = surface.client()?;
        if client.get_data::<smithay::xwayland::XWaylandClientData>().is_none() {
            return Some(Owner::Wayland(client.id()));
        }
        let pid = self.window_for_surface(surface).and_then(|w| w.x11_surface().and_then(|x| x.pid()));
        Some(Owner::X11(client.id(), pid))
    }

    /// The app `window` belongs to.
    pub(super) fn window_owner(&self, window: &Window) -> Option<Owner<ClientId>> {
        let surface = super::wm::surface_of(window)?;
        let client = surface.client()?;
        Some(match window.x11_surface() {
            Some(x11) => Owner::X11(client.id(), x11.pid()),
            None => Owner::Wayland(client.id()),
        })
    }

    /// A key or button press (or touch) with `serial` went to `surface`
    /// (none: to no client).
    pub(super) fn note_press(&mut self, serial: smithay::utils::Serial, surface: Option<&WlSurface>) {
        self.wm.last_press = surface.and_then(|s| s.client()).map(|c| (serial, c.id()));
        self.wm.dropped = None;
        if let Some(owner) = surface.and_then(|s| self.owner_of(s)) {
            self.wm.presses.note(owner, Instant::now());
        }
    }

    /// A drag was dropped on `surface`, and its app took it (#329).
    pub(super) fn note_drop(&mut self, surface: &WlSurface) {
        let Some(owner) = self.owner_of(surface) else { return };
        let window = self.window_for_surface(surface);
        tracing::debug!(app = window.as_ref().map(|w| super::window_list::describe(w).0), "a drop was taken");
        self.wm.dropped = Some(Dropped { owner, window, at: Instant::now() });
    }

    /// Whether `window` belongs to the app the latest drop went to (then
    /// forgotten: its first activation ends it), and that was recently
    /// enough for it to activate.
    fn take_drop_for(&mut self, window: &Window) -> bool {
        let Some(dropped) = self.wm.dropped.as_ref() else { return false };
        let target = self.window_owner(window);
        let same_window = dropped.window.as_ref() == Some(window);
        let Some(grants) = drop_grants(&dropped.owner, age(dropped.at), target.as_ref(), same_window) else { return false };
        self.wm.dropped = None;
        grants
    }

    /// A client made a token: decide whether it is for the user's input
    /// (kept with it). Tokens long past [`MAX_AGE`] are forgotten.
    pub(super) fn token_made(&mut self, data: &XdgActivationTokenData) {
        let privileged = data.client_id.as_ref().and_then(|id| self.display_handle.backend_handle().get_client_data(id.clone()).ok()).is_some_and(|d| d.downcast_ref::<super::ClientState>().is_some_and(|c| c.privileged));
        let decided = token_for_input(data, privileged, self.wm.last_press.as_ref());
        tracing::debug!(ok = decided.is_ok(), privileged, serial = ?data.serial.as_ref().map(|(s, _)| u32::from(*s)), "activation token");
        data.user_data.insert_if_missing(|| Made(decided));
        self.activation_state.retain_tokens(|_, d| age(d.timestamp) < MAX_AGE * 5);
    }

    /// Use up activation token `token` (an `xdg_activation_v1` token, a
    /// GTK startup id, an X11 window's `_NET_STARTUP_ID`) for a window of
    /// `target`: whether it takes focus.
    pub(super) fn use_token(&mut self, token: Option<&str>, target: Option<&Owner<ClientId>>) -> Result<(), Refusal> {
        let token = XdgActivationToken::from(token.ok_or(Refusal::NoToken)?.to_owned());
        let result = match self.activation_state.data_for_token(&token) {
            None => Err(Refusal::Unknown),
            Some(data) => verdict(made(data), data.timestamp, age(data.timestamp), data.client_id.as_ref(), target, &self.wm.presses),
        };
        self.activation_state.remove_token(&token);
        self.launch_ended(token.as_str(), super::launches::LaunchEnd::Used);
        result
    }

    /// Whether the window with keyboard focus surely belongs to the app
    /// `window` does.
    pub(super) fn focused_app_owns(&self, window: &Window) -> bool {
        let focused = self.seat.get_keyboard().and_then(|k| k.current_focus()).and_then(|f| self.window_for_focus(&f));
        let Some(focused) = focused else { return false };
        match (self.window_owner(&focused), self.window_owner(window)) {
            (Some(a), Some(b)) => a.surely_same(&b),
            _ => false,
        }
    }

    /// Focus `window` for an activation decided `result`; or, refused,
    /// unless the focused app is activating a window of its own, mark it
    /// wanting attention (and log why).
    /// `how`: what asked (for `helixctl`'s activation history).
    pub(super) fn activate_or_attention(&mut self, window: &Window, result: Result<(), Refusal>, how: &'static str) -> Activated {
        let app = super::window_list::describe(window).0;
        let after_drop = self.take_drop_for(window);
        let activated = match result {
            Ok(()) => {
                tracing::debug!(app, "activation granted");
                self.focus_window(window);
                Activated::Granted
            }
            Err(refusal) if self.focused_app_owns(window) => {
                tracing::debug!(app, token = %refusal, "activation granted: the focused app's own window");
                self.focus_window(window);
                Activated::OwnWindow(refusal)
            }
            Err(refusal) if after_drop => {
                tracing::debug!(app, token = %refusal, "activation granted after a drop");
                self.focus_window(window);
                Activated::AfterDrop(refusal)
            }
            Err(refusal) => {
                tracing::info!(app, reason = %refusal, "activation refused; the window wants attention");
                self.set_attention(window, true);
                Activated::Refused(refusal)
            }
        };
        let outcome = match &activated {
            Activated::Granted => "granted".to_owned(),
            Activated::OwnWindow(refusal) => format!("granted: the focused app's own window (token: {refusal})"),
            Activated::AfterDrop(refusal) => format!("granted after a drop (token: {refusal})"),
            Activated::Refused(refusal) => format!("refused: {refusal}; wants attention"),
        };
        self.note_activation(window, how, outcome);
        activated
    }

    /// `surface`'s window asks to be activated with `token` (an
    /// `xdg_activation_v1` token, or `None`): what came of it, if it is a
    /// window.
    pub fn activate_with_token(&mut self, token: Option<&str>, surface: &WlSurface, how: &'static str) -> Option<Activated> {
        let target = self.owner_of(surface);
        let result = self.use_token(token, target.as_ref());
        let window = self.window_for_surface(surface)?;
        Some(self.activate_or_attention(&window, result, how))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHELL: u32 = 1;
    const APP: u32 = 2;
    const OTHER: u32 = 3;
    const XWAYLAND: u32 = 4;

    fn check(issued: Instant, age: Duration, issuer: u32, target: &Owner<u32>, presses: &Presses<u32>) -> Result<(), Refusal> {
        verdict(Ok(()), issued, age, Some(&issuer), Some(target), presses)
    }

    #[test]
    fn a_token_lasts_while_the_user_does_nothing_elsewhere() {
        let issued = Instant::now();
        let presses = Presses::default();
        for secs in [9, 10, 15, 40, 119] {
            assert_eq!(check(issued, Duration::from_secs(secs), SHELL, &Owner::Wayland(APP), &presses), Ok(()), "{secs} s");
        }
    }

    #[test]
    fn presses_in_the_shell_and_the_app_do_not_count() {
        let issued = Instant::now();
        let mut presses = Presses::default();
        // Before the token: the press that made it, elsewhere.
        presses.note(Owner::Wayland(OTHER), issued - Duration::from_secs(1));
        presses.note(Owner::Wayland(SHELL), issued + Duration::from_secs(1));
        presses.note(Owner::Wayland(APP), issued + Duration::from_secs(2));
        assert_eq!(check(issued, Duration::from_secs(30), SHELL, &Owner::Wayland(APP), &presses), Ok(()));
    }

    #[test]
    fn a_press_in_another_app_refuses_the_token() {
        let issued = Instant::now();
        let mut presses = Presses::default();
        presses.note(Owner::Wayland(OTHER), issued + Duration::from_secs(3));
        assert_eq!(check(issued, Duration::from_secs(5), SHELL, &Owner::Wayland(APP), &presses), Err(Refusal::InteractedElsewhere));
        // The target unknown: any app but the maker counts.
        assert_eq!(verdict(Ok(()), issued, Duration::from_secs(5), Some(&SHELL), None, &presses), Err(Refusal::InteractedElsewhere));
    }

    #[test]
    fn x11_apps_are_told_apart_by_process() {
        let issued = Instant::now();
        let target = Owner::X11(XWAYLAND, Some(100));
        let mut presses = Presses::default();
        presses.note(Owner::X11(XWAYLAND, Some(100)), issued + Duration::from_secs(1));
        presses.note(Owner::X11(XWAYLAND, None), issued + Duration::from_secs(1));
        assert_eq!(check(issued, Duration::from_secs(20), SHELL, &target, &presses), Ok(()));
        presses.note(Owner::X11(XWAYLAND, Some(200)), issued + Duration::from_secs(2));
        assert_eq!(check(issued, Duration::from_secs(20), SHELL, &target, &presses), Err(Refusal::InteractedElsewhere));
    }

    #[test]
    fn the_cap_refuses_old_tokens() {
        let issued = Instant::now();
        let presses = Presses::default();
        assert_eq!(check(issued, MAX_AGE, SHELL, &Owner::Wayland(APP), &presses), Err(Refusal::Expired(MAX_AGE)));
    }

    #[test]
    fn what_was_decided_at_making_stands() {
        let issued = Instant::now();
        let presses = Presses::default();
        for refusal in [Refusal::NotLatestPress, Refusal::OtherClientsSurface] {
            assert_eq!(verdict(Err(refusal.clone()), issued, Duration::ZERO, Some(&APP), Some(&Owner::Wayland(APP)), &presses), Err(refusal));
        }
    }

    #[test]
    fn a_drop_lets_its_app_activate_soon_after() {
        let target = Owner::Wayland(APP);
        assert_eq!(drop_grants(&target, Duration::from_secs(4), Some(&Owner::Wayland(APP)), false), Some(true));
        assert_eq!(drop_grants(&target, DROP_GRANT, Some(&Owner::Wayland(APP)), false), Some(false), "too late");
        assert_eq!(drop_grants(&target, Duration::ZERO, Some(&Owner::Wayland(OTHER)), false), None, "another app's window");
        // X11 apps by process; the very window dropped on whatever its
        // process.
        let x11 = Owner::X11(XWAYLAND, Some(100));
        assert_eq!(drop_grants(&x11, Duration::ZERO, Some(&Owner::X11(XWAYLAND, Some(100))), false), Some(true));
        assert_eq!(drop_grants(&x11, Duration::ZERO, Some(&Owner::X11(XWAYLAND, Some(200))), false), None);
        let unknown = Owner::X11(XWAYLAND, None);
        assert_eq!(drop_grants(&unknown, Duration::ZERO, Some(&Owner::X11(XWAYLAND, None)), false), None, "unknown processes are not surely one app");
        assert_eq!(drop_grants(&unknown, Duration::ZERO, Some(&Owner::X11(XWAYLAND, None)), true), Some(true));
    }

    #[test]
    fn same_app() {
        assert!(Owner::Wayland(1).surely_same(&Owner::Wayland(1)));
        assert!(!Owner::Wayland(1).surely_same(&Owner::Wayland(2)));
        assert!(Owner::X11(4, Some(7)).surely_same(&Owner::X11(4, Some(7))));
        assert!(!Owner::X11(4, None).surely_same(&Owner::X11(4, None)), "X11 apps of unknown processes are not surely one");
        assert!(Owner::X11(4, None).maybe_same(&Owner::X11(4, Some(7))));
        assert!(!Owner::X11(4, Some(8)).maybe_same(&Owner::X11(4, Some(7))));
        assert!(!Owner::X11(4, None).maybe_same(&Owner::Wayland(4)));
    }

    #[test]
    fn refusals_say_why() {
        let reasons: Vec<String> = [Refusal::NoToken, Refusal::Unknown, Refusal::Expired(Duration::from_millis(130_240)), Refusal::InteractedElsewhere, Refusal::NotLatestPress, Refusal::OtherClientsSurface].iter().map(ToString::to_string).collect();
        assert_eq!(reasons[2], "expired (130.2 s old)");
        assert!(reasons[3].contains("another app"));
        let mut unique = reasons.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), reasons.len());
    }
}
