//! Window-management settings in action (helixdesktop/spec
//! `contracts/wayland/README.md`, "Window-management settings"): focus
//! following the pointer, auto-raise, modifier clicks, where new windows
//! and dialogs go, bells and locating the pointer.

use std::time::{Duration, Instant};

use helix_comp::wm_settings::FocusMode;
use super::window::Window;
use smithay::input::keyboard::xkb;
use smithay::input::pointer::{Focus, GrabStartData};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Point, Rectangle, SERIAL_COUNTER};

use super::frames::{client_rect, frame_top};
use super::grabs::{Edges, MoveGrab, ResizeGrab, ResizeTracking};
use super::input::{BTN_LEFT, BTN_MIDDLE, BTN_RIGHT};
use super::wm::{is_override_redirect, Takeover};
use super::Helix;

/// How long the pointer must rest before focus follows it
/// (`focus-change-on-pointer-rest`).
const REST: Duration = Duration::from_millis(150);

/// State behind the settings.
#[derive(Default)]
pub struct WmState {
    /// Waiting for the pointer to rest over this window.
    pending_focus: Option<(Window, Instant)>,
    /// Raise this window then (`auto-raise`).
    raise_at: Option<(Window, Instant)>,
    /// New Wayland windows waiting for their first buffer to be placed.
    pub unplaced: Vec<Window>,
    /// X11 windows full screen because they cover a monitor exactly,
    /// undecorated (borderless full screen; #226): they leave it when they
    /// stop covering it.
    pub legacy_fullscreen: Vec<Window>,
    /// Windows full screen that were maximized or tiled before, and that:
    /// leaving full screen takes them back to it (#355).
    pub under_fullscreen: Vec<(Window, super::wm::Takeover)>,
    /// New Wayland windows to focus at their initial commit (they get no
    /// keyboard focus or configure before it).
    pub focus_on_commit: Vec<Window>,
    /// Modal dialogs attached to their parent: (dialog, parent, offset).
    attached: Vec<(Window, Window, Point<i32, Logical>)>,
    /// Surfaces marked modal (`xdg_dialog_v1`).
    pub modal: Vec<WlSurface>,
    /// An action for a key that was not kept from the client.
    pub pending_action: Option<super::shortcuts::Action>,
    /// The seat's latest user interaction (a key or button press, or a
    /// touch) and the client it went to: activation tokens carrying this
    /// serial from that client are granted (`handlers.rs`).
    pub last_press: Option<(smithay::utils::Serial, smithay::reexports::wayland_server::backend::ClientId)>,
    /// The latest press each app got: a granted activation token is
    /// refused once the user pressed in another app (`activation.rs`).
    pub presses: super::activation::Presses<smithay::reexports::wayland_server::backend::ClientId>,
    /// The latest drag dropped on an app that took it, until that app
    /// activates a window or the user presses again: the app's
    /// activation soon after is granted (`activation.rs`, #329).
    pub dropped: Option<super::activation::Dropped>,
}

/// Which corner a modifier resize at `pos` moves: the window quarter the
/// pointer is in.
pub fn quadrant_edges(rect: Rectangle<i32, Logical>, pos: Point<f64, Logical>) -> u32 {
    let left = pos.x < f64::from(rect.loc.x) + f64::from(rect.size.w) / 2.0;
    let top = pos.y < f64::from(rect.loc.y) + f64::from(rect.size.h) / 2.0;
    (if top { 1 } else { 2 }) | (if left { 4 } else { 8 })
}

/// Where a new window of `size` (a title bar `top` above it) opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    Keep,
    At(Point<i32, Logical>),
    Maximize,
}

/// mutter's `MAX_UNMAXIMIZED_WINDOW_AREA`: with `auto-maximize`, a new
/// window covering more than this share of the work area opens maximized
/// (mutter's `place.c`, `maybe_automaximize`).
const AUTO_MAXIMIZE_SHARE: f64 = 0.8;

/// Placement of a new window without a parent.
pub fn place_toplevel(area: Rectangle<i32, Logical>, size: (i32, i32), top: i32, center: bool, auto_maximize: bool) -> Placement {
    // Nearly as large as the work area (an app restoring the size it had
    // on a screen it could not see the panels of, e.g. Slack's 1920x1018
    // below a 32 px panel): maximized, rather than placed with a band of
    // the desktop above or below it.
    let window_area = f64::from(size.0) * f64::from(size.1 + top);
    let work_area = f64::from(area.size.w) * f64::from(area.size.h);
    if auto_maximize && window_area > work_area * AUTO_MAXIMIZE_SHARE {
        return Placement::Maximize;
    }
    if center {
        let x = area.loc.x + (area.size.w - size.0) / 2;
        let y = area.loc.y + ((area.size.h - size.1 - top) / 2).max(0) + top;
        return Placement::At((x, y).into());
    }
    Placement::Keep
}

/// Whether `window` cannot be resized: its minimum and maximum sizes are
/// the same (mutter then gives it no maximize function).
pub fn fixed_size(window: &Window) -> bool {
    if let Some(toplevel) = window.toplevel() {
        let (min, max) = smithay::wayland::compositor::with_states(toplevel.wl_surface(), |states| {
            let mut cached = states.cached_state.get::<smithay::wayland::shell::xdg::SurfaceCachedState>();
            let current = cached.current();
            (current.min_size, current.max_size)
        });
        return min.w > 0 && min.h > 0 && min == max;
    }
    window.x11_surface().is_some_and(|x| matches!((x.min_size(), x.max_size()), (Some(min), Some(max)) if min == max))
}

/// Placement of a dialog over `parent` (its own area): centered, or at the
/// parent's top edge when attached.
pub fn place_dialog(parent: Rectangle<i32, Logical>, size: (i32, i32), top: i32, attached: bool) -> Point<i32, Logical> {
    let x = parent.loc.x + (parent.size.w - size.0) / 2;
    let y = if attached { parent.loc.y + top } else { parent.loc.y + (parent.size.h - size.1) / 2 };
    (x, y).into()
}

impl Helix {
    /// Settings changed (or start): follow them.
    pub fn apply_wm_settings(&mut self) {
        let settings = helix_comp::wm_settings::read();
        let sym = |name: &String| {
            let sym = xkb::keysym_from_name(name, xkb::KEYSYM_NO_FLAGS);
            (sym.raw() != 0).then_some(sym)
        };
        let overlay = settings.overlay_keys.iter().filter_map(sym).collect();
        let locate = settings.locate_pointer_key.as_ref().and_then(sym);
        self.shortcuts.set_special_keys(overlay, locate);
        let mods = |m: &helix_comp::wm_settings::Modifiers| super::shortcuts::Mods { alt: m.alt, logo: m.logo, ctrl: m.ctrl, shift: m.shift };
        let key = |name: &str| super::keybindings::key_from_name(name);
        let mut own: Vec<_> = settings.session_keys.iter().filter_map(|(m, k, n)| Some((mods(m), key(k)?, super::shortcuts::Action::SwitchVt(*n)))).collect();
        own.extend(settings.rotate_monitor.iter().filter_map(|(m, k)| Some((mods(m), key(k)?, super::shortcuts::Action::RotateMonitor))));
        own.extend(settings.switch_monitor.iter().filter_map(|(m, k)| Some((mods(m), key(k)?, super::shortcuts::Action::SwitchMonitor))));
        self.shortcuts.set_own_keys(own);
        if settings != self.wm_settings {
            tracing::info!(?settings.focus_mode, "window-management settings");
        }
        self.cursors.set_theme(&settings.cursor_theme, settings.cursor_size);
        let luminance_changed = settings.output_luminance != self.wm_settings.output_luminance;
        self.wm_settings = settings;
        self.set_x11_root_cursor();
        if luminance_changed {
            self.apply_luminance();
        }
    }

    /// Focus the window the pointer is over, as `focus-mode` says.
    pub fn focus_follows_pointer(&mut self, pos: Point<f64, Logical>) {
        let mode = self.wm_settings.focus_mode;
        if mode == FocusMode::Click || self.lock.locked || self.seat.get_pointer().unwrap().is_grabbed() || self.over_panel(pos) {
            return;
        }
        let under = self.window_under(pos).map(|(w, _)| w.clone()).filter(|w| !is_override_redirect(w));
        let focused = self.focused_window();
        match under {
            Some(window) if focused.as_ref() != Some(&window) => {
                if self.wm_settings.focus_on_rest {
                    self.wm.pending_focus = Some((window, Instant::now()));
                } else {
                    self.focus_by_pointer(&window);
                }
            }
            Some(_) => self.wm.pending_focus = None,
            None => {
                self.wm.pending_focus = None;
                if mode == FocusMode::Mouse && focused.is_some() && self.frame_under(pos).is_none() {
                    self.unfocus_all();
                }
            }
        }
    }

    fn focus_by_pointer(&mut self, window: &Window) {
        self.focus_window_with(window, false);
        if self.wm_settings.auto_raise {
            let delay = Duration::from_millis(u64::from(self.wm_settings.auto_raise_delay_ms));
            self.wm.raise_at = Some((window.clone(), Instant::now() + delay));
        }
    }

    /// A modifier click (`mouse-button-modifier`) on `window`: move, resize
    /// or the window menu. True when it was one.
    pub fn modifier_click(&mut self, window: &Window, button: u32, pos: Point<f64, Logical>) -> bool {
        let Some(want) = self.wm_settings.modifier else { return false };
        let held = self.seat.get_keyboard().map(|k| k.modifier_state());
        let Some(held) = held else { return false };
        let ok = (!want.logo || held.logo) && (!want.alt || held.alt) && (!want.ctrl || held.ctrl) && (!want.shift || held.shift);
        if !ok || is_override_redirect(window) {
            return false;
        }
        let (resize_button, menu_button) =
            if self.wm_settings.resize_with_right_button { (BTN_RIGHT, BTN_MIDDLE) } else { (BTN_MIDDLE, BTN_RIGHT) };
        let pointer = self.seat.get_pointer().unwrap();
        let start_data = GrabStartData { focus: None, button, location: pos };
        let serial = SERIAL_COUNTER.next_serial();
        self.focus_window(window);
        if button == BTN_LEFT {
            // A maximized window: restored under the pointer once it
            // really moves.
            let unmaximize = self.is_any_taken_over(window);
            let initial_location = self.space.element_location(window).unwrap_or_default();
            let grab = MoveGrab { start_data, window: window.clone(), initial_location, follow: false, unmaximize, ended: false };
            pointer.set_grab(self, grab, serial, Focus::Clear);
        } else if button == resize_button {
            if self.is_taken_over(window, Takeover::Maximized) || self.is_taken_over(window, Takeover::Fullscreen) {
                return true;
            }
            let Some(initial) = client_rect(&self.space, window) else { return true };
            let edges = Edges::from_bits(quadrant_edges(initial, pos));
            self.resize = Some(ResizeTracking { window: window.clone(), edges, initial, finished: false });
            let grab = ResizeGrab { start_data, window: window.clone(), edges, initial, last_size: initial.size, follow: false };
            pointer.set_grab(self, grab, serial, Focus::Clear);
        } else if button == menu_button {
            self.send_window_menu(window, pos.to_i32_round(), false);
        } else {
            return false;
        }
        true
    }

    /// Show a new window: focused and on top, or (`focus-new-windows`
    /// `strict`, while another window has focus) just below the focused one.
    pub fn map_new_window(&mut self, window: &Window, location: Point<i32, Logical>) {
        let focused = self.focused_window();
        self.space.map_element(window.clone(), location, true);
        self.animations.window_opened(self.wm_settings.motion, window);
        match focused.filter(|_| self.wm_settings.strict_new_windows) {
            Some(focused) => {
                self.space.raise_element(&focused, false);
                self.restack_above();
            }
            // A new xdg toplevel is focused at its initial commit, so that
            // its first configure follows that commit (xdg-shell).
            None if window.toplevel().is_some_and(|t| !t.is_initial_configure_sent()) => self.wm.focus_on_commit.push(window.clone()),
            None => self.focus_window(window),
        }
    }

    /// Whether `window` is a modal dialog (`xdg_dialog_v1` or
    /// `gtk_surface1` modal; X11 `_NET_WM_STATE_MODAL`).
    pub fn is_modal(&self, window: &Window) -> bool {
        match window.toplevel() {
            Some(t) => self.wm.modal.contains(t.wl_surface()),
            None => window.x11_surface().is_some_and(|x| x.is_modal()),
        }
    }

    /// The modal dialog focus meant for `window` goes to, as mutter's
    /// `meta_window_focus` does: its modal dialog, or that dialog's own
    /// modal dialog, and so on.
    pub fn modal_dialog_of(&self, window: &Window) -> Option<Window> {
        let mut found = None;
        let mut parent = window.clone();
        // A bound, in case parents loop.
        for _ in 0..8 {
            let Some(dialog) = self
                .space
                .elements()
                .rev()
                .find(|w| {
                    *w != &parent
                        && *w != window
                        // Not before its first configure (xdg-shell).
                        && w.toplevel().is_none_or(|t| t.is_initial_configure_sent())
                        && self.is_modal(w)
                        && self.parent_of(w).as_ref() == Some(&parent)
                })
                .cloned()
            else {
                break;
            };
            parent = dialog.clone();
            found = Some(dialog);
        }
        found
    }

    /// `surface`'s window became a modal dialog, or got a parent: if its
    /// parent has focus, focus goes on to the dialog (an app may activate
    /// the parent just before saying whose dialog it is).
    pub fn modal_dialog_changed(&mut self, surface: &WlSurface) {
        let Some(dialog) = self.window_for_surface(surface) else { return };
        self.modal_window_changed(&dialog);
    }

    /// [`Self::modal_dialog_changed`], for the dialog's window.
    pub fn modal_window_changed(&mut self, dialog: &Window) {
        let Some(parent) = self.parent_of(dialog) else { return };
        if self.is_modal(dialog) && self.focused_window().as_ref() == Some(&parent) && self.modal_dialog_of(&parent).is_some() {
            self.focus_window(&parent);
        }
    }

    /// The window `window` is a dialog of, if any.
    pub(super) fn parent_of(&self, window: &Window) -> Option<Window> {
        if let Some(toplevel) = window.toplevel() {
            let parent = toplevel.parent()?;
            return self.window_for_surface(&parent);
        }
        let transient_for = window.x11_surface()?.transient_for()?;
        self.space.elements().find(|w| w.x11_surface().is_some_and(|x| x.window_id() == transient_for)).cloned()
    }

    /// A new window has its size: put it where the settings say.
    pub fn place_new_window(&mut self, window: &Window) {
        self.wm.unplaced.retain(|w| w != window);
        self.log_mapped(window);
        // Maximized, fullscreen or tiled before its first frame (it asked
        // before mapping): it is where that put it.
        if self.restore.iter().any(|(w, _, _)| w == window) {
            return;
        }
        let size = window.geometry().size;
        let top = frame_top(window);
        if let Some(parent) = self.parent_of(window) {
            let Some(parent_rect) = client_rect(&self.space, &parent) else { return };
            let modal = window.toplevel().is_some_and(|t| self.wm.modal.contains(t.wl_surface()));
            let attach = modal && self.wm_settings.attach_modal_dialogs;
            let mut at = place_dialog(parent_rect, (size.w, size.h), top, attach);
            if let Some(area) = self.output_of(&parent).and_then(|o| self.usable_area_of(&o)) {
                at.x = at.x.clamp(area.loc.x, (area.loc.x + area.size.w - size.w).max(area.loc.x));
                at.y = at.y.clamp(area.loc.y + top, (area.loc.y + area.size.h - size.h).max(area.loc.y + top));
            }
            self.place_at(window, at);
            if attach {
                self.wm.attached.push((window.clone(), parent, at - parent_rect.loc));
            }
            return;
        }
        let Some(area) = self.pointer_output().and_then(|o| self.usable_area_of(&o)) else { return };
        // mutter does not auto-maximize a window that cannot be resized.
        let auto_maximize = self.wm_settings.auto_maximize && !fixed_size(window);
        match place_toplevel(area, (size.w, size.h), top, self.wm_settings.center_new_windows, auto_maximize) {
            Placement::Keep => {}
            Placement::At(at) => self.place_at(window, at),
            Placement::Maximize => self.maximize(window),
        }
    }

    fn place_at(&mut self, window: &Window, at: Point<i32, Logical>) {
        // Where it goes back, for a new window that starts hidden (#288).
        self.place(window, at, false);
        self.restack_above();
        if let Some(x11) = window.x11_surface() {
            let _ = x11.configure(Rectangle::new(at, window.geometry().size));
        }
    }

    /// `parent` moved to `location`: its attached dialogs follow.
    pub fn move_attached(&mut self, parent: &Window, location: Point<i32, Logical>) {
        self.wm.attached.retain(|(d, p, _)| self.space.elements().any(|e| e == d) && self.space.elements().any(|e| e == p));
        let children: Vec<(Window, Point<i32, Logical>)> =
            self.wm.attached.iter().filter(|(_, p, _)| p == parent).map(|(d, _, o)| (d.clone(), *o)).collect();
        for (dialog, offset) in children {
            self.place_at(&dialog, location + offset);
        }
    }

    /// An app rang the bell (`xdg_system_bell_v1`; `surface` if it said
    /// which).
    pub fn ring_bell(&mut self, surface: Option<&WlSurface>) {
        let window = surface.and_then(|s| self.window_for_surface(s));
        self.ring_bell_for(window);
    }

    /// An X11 app rang the bell (XKB), for `window` (0: none).
    pub fn x11_bell(&mut self, window: u32) {
        let found = (window != 0)
            .then(|| self.space.elements().find(|w| w.x11_surface().is_some_and(|x| x.window_id() == window)).cloned())
            .flatten();
        self.ring_bell_for(found);
    }

    /// The bell, for `window` (else the focused one).
    fn ring_bell_for(&mut self, window: Option<Window>) {
        tracing::debug!(for_window = window.is_some(), "bell");
        let window = window.or_else(|| self.focused_window());
        if self.wm_settings.audible_bell {
            helix_settings::sound::play(&helix_settings::sound::Sound::Name("bell".into()));
        }
        if !self.wm_settings.visual_bell {
            return;
        }
        let area = if self.wm_settings.fullscreen_flash {
            window.as_ref().and_then(|w| self.output_of(w)).or_else(|| self.pointer_output()).and_then(|o| self.space.output_geometry(&o))
        } else {
            window.as_ref().and_then(|w| {
                let rect = client_rect(&self.space, w)?;
                let top = frame_top(w);
                Some(Rectangle::new((rect.loc.x, rect.loc.y - top).into(), (rect.size.w, rect.size.h + top).into()))
            })
        };
        if let Some(area) = area {
            self.frames.flash(area);
            self.render_all();
        }
    }

    /// Show where the pointer is.
    pub fn locate_pointer(&mut self) {
        let pos = self.seat.get_pointer().unwrap().current_location();
        self.frames.locate(pos);
        self.render_all();
    }

    /// Every 50 ms: rest focus, auto-raise, animations.
    pub fn wm_tick(&mut self) {
        let now = Instant::now();
        if let Some((window, since)) = self.wm.pending_focus.clone() {
            if now.duration_since(since) >= REST {
                self.wm.pending_focus = None;
                let pos = self.seat.get_pointer().unwrap().current_location();
                let still = self.window_under(pos).is_some_and(|(w, _)| *w == window);
                if still {
                    self.focus_by_pointer(&window);
                }
            }
        }
        if let Some((window, at)) = self.wm.raise_at.clone() {
            if now >= at {
                self.wm.raise_at = None;
                if self.focused_window().as_ref() == Some(&window) {
                    self.space.raise_element(&window, false);
                    self.restack_above();
                }
            }
        }
        self.alive_tick(now);
        self.idle_inhibit_tick();
        self.release_hidden_barriers();
        self.remote_share_tick();
        self.keep_tick();
        self.launches_tick(now);
        if self.frames.animate(now) {
            self.render_all();
        }
    }

    /// Run an action from a key the client also got.
    pub fn run_pending_action(&mut self, time: u32) {
        if let Some(action) = self.wm.pending_action.take() {
            self.run_shortcut(action, time);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    #[test]
    fn quadrants() {
        let rect = r(0, 0, 100, 100);
        assert_eq!(quadrant_edges(rect, (10.0, 10.0).into()), 5, "top-left");
        assert_eq!(quadrant_edges(rect, (90.0, 90.0).into()), 10, "bottom-right");
        assert_eq!(quadrant_edges(rect, (90.0, 10.0).into()), 9);
    }

    #[test]
    fn new_windows() {
        let area = r(0, 32, 1000, 768);
        assert_eq!(place_toplevel(area, (400, 300), 0, false, true), Placement::Keep);
        assert_eq!(place_toplevel(area, (400, 300), 0, true, true), Placement::At((300, 266).into()));
        assert_eq!(place_toplevel(area, (400, 300), 34, true, true), Placement::At((300, 32 + 217 + 34).into()));
        assert_eq!(place_toplevel(area, (1000, 768), 0, true, true), Placement::Maximize);
        assert_eq!(place_toplevel(area, (1000, 768), 0, true, false), Placement::At((0, 32).into()));
        // More than 80% of the work area's area (mutter's rule).
        assert_eq!(place_toplevel(area, (1000, 615), 0, true, true), Placement::Maximize);
        assert_eq!(place_toplevel(area, (1000, 614), 0, false, true), Placement::Keep);
        assert_eq!(place_toplevel(area, (1000, 590), 25, false, true), Placement::Maximize, "title bar included");
        // Slack restoring 1920x1018 below a 32 px panel on 1920x1080.
        assert_eq!(place_toplevel(r(0, 32, 1920, 1048), (1920, 1018), 0, true, true), Placement::Maximize);
        let parent = r(100, 100, 600, 400);
        assert_eq!(place_dialog(parent, (200, 100), 0, false), (300, 250).into());
        assert_eq!(place_dialog(parent, (200, 100), 0, true), (300, 100).into());
    }
}
