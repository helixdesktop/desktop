//! Each Wayland window's latest `xdg_toplevel` and `gtk_surface1`
//! requests and what Helix did with them, for `helixctl`
//! (`wayland.requests`, helixdesktop/desktop#334; helixdesktop/spec
//! `contracts/dbus/org.helixdesktop.Windows.md`).
//!
//! Kept cheap, as most of it is never looked at: a fixed number of
//! entries per window, in its surface's data, each a small enum and the
//! time; words are made only when the window is inspected.
//! `set_min_size` and `set_max_size` are double-buffered, so they are
//! logged when a commit changes them. Titles (which some apps change all
//! the time) and `set_app_id` are not logged.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Instant;

use serde_json::{json, Value as Json};
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::ResizeEdge;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{Logical, Size};
use smithay::wayland::compositor::with_states;
use smithay::wayland::shell::xdg::{SurfaceCachedState, XDG_TOPLEVEL_ROLE};

use super::activation::Activated;

/// How many requests are kept per window.
pub const KEPT: usize = 16;

/// A request, with the arguments that tell.
#[derive(Debug, Clone, PartialEq)]
pub enum Request {
    Move { serial: u32 },
    Resize { serial: u32, edges: ResizeEdge },
    SetMaximized,
    UnsetMaximized,
    /// With an output named or not.
    SetFullscreen { output: bool },
    UnsetFullscreen,
    SetMinimized,
    ShowWindowMenu { serial: u32, x: i32, y: i32 },
    /// The new parent's surface, if any.
    SetParent(Option<WlSurface>),
    SetMinSize(Size<i32, Logical>),
    SetMaxSize(Size<i32, Logical>),
    GtkSetModal,
    GtkUnsetModal,
    GtkPresent,
    /// With a startup id or not.
    GtkRequestFocus { startup_id: bool },
    GtkTitlebarGesture { gesture: u32 },
}

/// Why a request did nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ignored {
    /// Not (yet, or any more) a window Helix knows.
    NoWindow,
    /// The serial is not of a press still held on this client.
    NotAHeldPress,
    /// The window is not shown (minimized, on another workspace).
    NotShown,
    /// No monitor for it.
    NoMonitor,
    /// Not maximized, tiled or full screen.
    NotTakenOver,
    AlreadyMinimized,
    /// The shell does not list it, or there is no shell.
    NotInShell,
    UnknownGesture,
}

impl Ignored {
    fn why(self) -> &'static str {
        match self {
            Self::NoWindow => "not a window Helix knows (yet)",
            Self::NotAHeldPress => "the serial is not of a press or touch still held on this client",
            Self::NotShown => "the window is not shown",
            Self::NoMonitor => "no monitor for it",
            Self::NotTakenOver => "not maximized, tiled or full screen",
            Self::AlreadyMinimized => "already minimized",
            Self::NotInShell => "the shell does not list it (or no shell runs)",
            Self::UnknownGesture => "an unknown gesture",
        }
    }
}

/// What Helix did.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// Done as asked.
    Granted,
    /// A move or resize: by the pointer or a touch.
    Grabbed { touch: bool },
    /// Taken as the window's state, nothing to grant (sizes, parent,
    /// modality).
    Applied,
    Ignored(Ignored),
    /// An activation without a good token.
    Activation(Activated),
}

/// One logged request.
#[derive(Debug, Clone)]
struct Entry {
    seq: u32,
    at: Instant,
    request: Request,
    outcome: Outcome,
}

/// A window's latest requests, oldest first.
#[derive(Debug, Default)]
pub struct RequestLog {
    entries: VecDeque<Entry>,
    /// How many were ever logged (the next entry's `seq`).
    next: u32,
    /// The sizes the last commit had.
    min_size: Size<i32, Logical>,
    max_size: Size<i32, Logical>,
}

impl RequestLog {
    fn push(&mut self, request: Request, outcome: Outcome) {
        if self.entries.len() >= KEPT {
            self.entries.pop_front();
        }
        self.entries.push_back(Entry { seq: self.next, at: Instant::now(), request, outcome });
        self.next = self.next.wrapping_add(1);
    }
}

fn with_log<R>(surface: &WlSurface, f: impl FnOnce(&mut RequestLog) -> R) -> R {
    with_states(surface, |states| {
        states.data_map.insert_if_missing_threadsafe(|| Mutex::new(RequestLog::default()));
        let log = states.data_map.get::<Mutex<RequestLog>>().expect("just inserted");
        let mut log = log.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut log)
    })
}

/// Log `request` to `surface` and what came of it.
pub fn note(surface: &WlSurface, request: Request, outcome: Outcome) {
    with_log(surface, |log| log.push(request, outcome));
}

/// A commit of `surface`: log its new minimum or maximum size, if a
/// toplevel's changed.
pub fn commit(surface: &WlSurface) {
    with_states(surface, |states| {
        if states.role != Some(XDG_TOPLEVEL_ROLE) {
            return;
        }
        let (min, max) = {
            let mut cached = states.cached_state.get::<SurfaceCachedState>();
            let c = cached.current();
            (c.min_size, c.max_size)
        };
        states.data_map.insert_if_missing_threadsafe(|| Mutex::new(RequestLog::default()));
        let Some(log) = states.data_map.get::<Mutex<RequestLog>>() else { return };
        let mut log = log.lock().unwrap_or_else(|e| e.into_inner());
        if log.min_size != min {
            log.min_size = min;
            log.push(Request::SetMinSize(min), Outcome::Applied);
        }
        if log.max_size != max {
            log.max_size = max;
            log.push(Request::SetMaxSize(max), Outcome::Applied);
        }
    });
}

fn edges_name(edges: ResizeEdge) -> &'static str {
    match edges {
        ResizeEdge::None => "none",
        ResizeEdge::Top => "top",
        ResizeEdge::Bottom => "bottom",
        ResizeEdge::Left => "left",
        ResizeEdge::TopLeft => "top_left",
        ResizeEdge::BottomLeft => "bottom_left",
        ResizeEdge::Right => "right",
        ResizeEdge::TopRight => "top_right",
        ResizeEdge::BottomRight => "bottom_right",
        _ => "unknown",
    }
}

fn gesture_name(gesture: u32) -> Json {
    match gesture {
        1 => json!("double_click"),
        2 => json!("right_click"),
        3 => json!("middle_click"),
        other => json!(other),
    }
}

/// A request's name in its protocol and its arguments; `parent_id` gives
/// a parent surface's window id.
fn describe_request(request: &Request, parent_id: &dyn Fn(&WlSurface) -> Option<u32>) -> (&'static str, Json) {
    match request {
        Request::Move { serial } => ("xdg_toplevel.move", json!({ "serial": serial })),
        Request::Resize { serial, edges } => ("xdg_toplevel.resize", json!({ "serial": serial, "edges": edges_name(*edges) })),
        Request::SetMaximized => ("xdg_toplevel.set_maximized", json!({})),
        Request::UnsetMaximized => ("xdg_toplevel.unset_maximized", json!({})),
        Request::SetFullscreen { output } => ("xdg_toplevel.set_fullscreen", json!({ "output": output })),
        Request::UnsetFullscreen => ("xdg_toplevel.unset_fullscreen", json!({})),
        Request::SetMinimized => ("xdg_toplevel.set_minimized", json!({})),
        Request::ShowWindowMenu { serial, x, y } => ("xdg_toplevel.show_window_menu", json!({ "serial": serial, "x": x, "y": y })),
        Request::SetParent(parent) => ("xdg_toplevel.set_parent", json!({ "parent": parent.as_ref().and_then(parent_id) })),
        Request::SetMinSize(s) => ("xdg_toplevel.set_min_size", json!({ "width": s.w, "height": s.h })),
        Request::SetMaxSize(s) => ("xdg_toplevel.set_max_size", json!({ "width": s.w, "height": s.h })),
        Request::GtkSetModal => ("gtk_surface1.set_modal", json!({})),
        Request::GtkUnsetModal => ("gtk_surface1.unset_modal", json!({})),
        Request::GtkPresent => ("gtk_surface1.present", json!({})),
        Request::GtkRequestFocus { startup_id } => ("gtk_surface1.request_focus", json!({ "startup_id": startup_id })),
        Request::GtkTitlebarGesture { gesture } => ("gtk_surface1.titlebar_gesture", json!({ "gesture": gesture_name(*gesture) })),
    }
}

/// `result` (`granted`, `applied`, `ignored` or `refused`) and why.
fn describe_outcome(outcome: &Outcome) -> (&'static str, Option<String>) {
    match outcome {
        Outcome::Granted => ("granted", None),
        Outcome::Grabbed { touch } => ("granted", Some(if *touch { "a touch grab" } else { "a pointer grab" }.to_owned())),
        Outcome::Applied => ("applied", None),
        Outcome::Ignored(why) => ("ignored", Some(why.why().to_owned())),
        Outcome::Activation(Activated::Granted) => ("granted", None),
        Outcome::Activation(Activated::OwnWindow(refusal)) => ("granted", Some(format!("the focused app's own window (token: {refusal})"))),
        Outcome::Activation(Activated::AfterDrop(refusal)) => ("granted", Some(format!("after a drop (token: {refusal})"))),
        Outcome::Activation(Activated::Refused(refusal)) => ("refused", Some(format!("{refusal}; the window wants attention"))),
    }
}

/// `surface`'s logged requests, oldest first.
pub fn describe(surface: &WlSurface, parent_id: &dyn Fn(&WlSurface) -> Option<u32>) -> Json {
    let entries: Vec<Entry> = with_states(surface, |states| {
        states.data_map.get::<Mutex<RequestLog>>().map(|l| l.lock().unwrap_or_else(|e| e.into_inner()).entries.iter().cloned().collect()).unwrap_or_default()
    });
    Json::Array(
        entries
            .iter()
            .map(|e| {
                let (request, args) = describe_request(&e.request, parent_id);
                let (result, why) = describe_outcome(&e.outcome);
                json!({
                    "seq": e.seq,
                    "ms_ago": super::inspect::ms_since(e.at),
                    "request": request,
                    "args": args,
                    "result": result,
                    "why": why,
                })
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ring_keeps_the_latest() {
        let mut log = RequestLog::default();
        for serial in 0..(KEPT as u32 + 5) {
            log.push(Request::Move { serial }, Outcome::Ignored(Ignored::NotAHeldPress));
        }
        assert_eq!(log.entries.len(), KEPT);
        assert_eq!(log.entries.front().unwrap().seq, 5);
        assert_eq!(log.entries.back().unwrap().request, Request::Move { serial: KEPT as u32 + 4 });
        assert_eq!(log.next, KEPT as u32 + 5);
    }

    #[test]
    fn requests_and_outcomes_in_words() {
        let none = |_: &WlSurface| None;
        let (name, args) = describe_request(&Request::Resize { serial: 7, edges: ResizeEdge::BottomRight }, &none);
        assert_eq!(name, "xdg_toplevel.resize");
        assert_eq!(args, json!({ "serial": 7, "edges": "bottom_right" }));
        assert_eq!(describe_request(&Request::GtkTitlebarGesture { gesture: 1 }, &none).1, json!({ "gesture": "double_click" }));
        assert_eq!(describe_request(&Request::SetParent(None), &none).1, json!({ "parent": null }));
        assert_eq!(describe_outcome(&Outcome::Ignored(Ignored::NotTakenOver)), ("ignored", Some("not maximized, tiled or full screen".to_owned())));
        let (result, why) = describe_outcome(&Outcome::Activation(Activated::Refused(super::super::activation::Refusal::NoToken)));
        assert_eq!(result, "refused");
        assert!(why.unwrap().starts_with("no token"));
    }
}
