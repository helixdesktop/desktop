//! Where X11 windows are and how big, as the apps see it: the edge cases of
//! `tests/x11_cases.md` about ConfigureRequest replies, root-relative
//! positions, size hints, states set before mapping, `_GTK_FRAME_EXTENTS`,
//! sync requests and `_NET_WM_MOVERESIZE` (#191).
//!
//! Runs the real `helix-comp` headless; needs `dbus-daemon` and Xwayland
//! (as every headless session), skipped otherwise.

mod common;

use std::time::Duration;

use common::xwm::{self, until, X};
use x11rb::connection::Connection;
use x11rb::properties::WmSizeHints;
use x11rb::protocol::xproto::{AtomEnum, ConfigureNotifyEvent, ConfigureWindowAux, ConnectionExt, StackMode, Window};
use x11rb::protocol::Event;

const MAXIMIZED: [&str; 2] = ["_NET_WM_STATE_MAXIMIZED_HORZ", "_NET_WM_STATE_MAXIMIZED_VERT"];

/// The next ConfigureNotify `window` gets, within 5 seconds.
fn next_configure(x: &X, window: Window, what: &str) -> ConfigureNotifyEvent {
    x.wait_event(what, |e| match e {
        Event::ConfigureNotify(c) if c.window == window => Some(*c),
        _ => None,
    })
}

/// The last ConfigureNotify `window` got in the next `time`.
fn last_configure(x: &X, window: Window, time: Duration) -> Option<ConfigureNotifyEvent> {
    x.events_for(time).into_iter().rev().find_map(|e| match e {
        Event::ConfigureNotify(c) if c.window == window => Some(c),
        _ => None,
    })
}

/// Where and how big the window really is (on the root).
fn rect(x: &X, window: Window) -> (i16, i16, u16, u16) {
    let (px, py) = x.position(window);
    let (w, h) = x.size(window);
    (px, py, w, h)
}

/// X35: a request the window manager does not follow (a maximized window
/// asking for another size) is still answered, with a ConfigureNotify of
/// where the window is (ICCCM 4.1.5); apps wait for one.
#[test]
fn a_refused_request_is_answered() {
    let Some(session) = xwm::session() else { return };
    let x = X::new(&session);
    let window = x.mapped();
    x.net_wm_state(window, 1, &MAXIMIZED);
    until("the window was not maximized", || x.size(window).0 == xwm::SCREEN.0);
    std::thread::sleep(Duration::from_millis(300));
    x.drain();
    x.conn.configure_window(window, &ConfigureWindowAux::new().width(300).height(200)).unwrap();
    x.flush();
    let answer = next_configure(&x, window, "the refused request got no ConfigureNotify");
    let (px, py, w, h) = rect(&x, window);
    assert_eq!((answer.x, answer.y, answer.width, answer.height), (px, py, w, h), "the answer is not where the window is");
}

/// X35: an app window asking to move (which Helix places itself) gets an
/// answer too.
#[test]
fn a_refused_move_is_answered() {
    let Some(session) = xwm::session() else { return };
    let x = X::new(&session);
    let window = x.mapped();
    x.sync();
    x.drain();
    let (px, py) = x.position(window);
    let asked = x.conn.configure_window(window, &ConfigureWindowAux::new().x(i32::from(px) + 37).y(i32::from(py) + 23)).unwrap().sequence_number() as u16;
    x.flush();
    // The answer to this request, not a ConfigureNotify from before it
    // (#235). ICCCM 4.1.5 has a synthetic one when the window doesn't
    // move; a real one (the window manager configuring it where it is)
    // tells the same without reparenting, in root coordinates.
    let answer = x.wait_event("the move request got no ConfigureNotify", |e| match e {
        Event::ConfigureNotify(c) if c.window == window && (c.sequence.wrapping_sub(asked) as i16) >= 0 => Some(*c),
        _ => None,
    });
    let (nx, ny) = x.position(window);
    assert_eq!((answer.x, answer.y), (nx, ny), "the answer is not where the window is");
}

/// X36: a request only says what it changes: asking for a width leaves
/// the height and position alone.
#[test]
fn a_request_changes_only_what_it_asks() {
    let Some(session) = xwm::session() else { return };
    let x = X::new(&session);
    let window = x.mapped();
    std::thread::sleep(Duration::from_millis(300));
    let (px, py, _, h) = rect(&x, window);
    x.conn.configure_window(window, &ConfigureWindowAux::new().width(321)).unwrap();
    x.flush();
    until("the width did not change", || x.size(window).0 == 321);
    assert_eq!(rect(&x, window), (px, py, 321, h), "more than the width changed");
}

/// X37: raising or lowering itself (Wine) gets an answer, whatever the
/// window manager decides, and odd stacking modes do no harm.
#[test]
fn stacking_requests_are_answered() {
    let Some(session) = xwm::session() else { return };
    let x = X::new(&session);
    let other = x.mapped();
    let window = x.mapped();
    std::thread::sleep(Duration::from_millis(300));
    x.drain();
    x.conn.configure_window(window, &ConfigureWindowAux::new().stack_mode(StackMode::BELOW)).unwrap();
    x.flush();
    next_configure(&x, window, "a stacking request got no ConfigureNotify");
    for mode in [StackMode::TOP_IF, StackMode::BOTTOM_IF, StackMode::OPPOSITE, StackMode::ABOVE] {
        x.conn.configure_window(window, &ConfigureWindowAux::new().stack_mode(mode).sibling(other)).unwrap();
    }
    x.flush();
    xwm::wm_still_works(&session);
}

/// X38: the window is told where it really is on the root, every time it
/// is put somewhere (tooltips and dropdowns are placed from it; Firefox's
/// address bar dropdown was misplaced).
#[test]
fn the_window_is_told_where_it_is() {
    let Some(session) = xwm::session() else { return };
    let x = X::new(&session);
    let window = x.window();
    x.map(window);
    until("the window manager never managed the window", || x.managed(window));
    let last = last_configure(&x, window, Duration::from_millis(500));
    let (px, py, w, h) = rect(&x, window);
    if let Some(last) = last {
        assert_eq!((last.x, last.y, last.width, last.height), (px, py, w, h), "the last ConfigureNotify is not where the window is");
    }
    x.net_wm_state(window, 1, &MAXIMIZED);
    until("the window was not maximized", || x.size(window).0 == xwm::SCREEN.0);
    let last = last_configure(&x, window, Duration::from_millis(500)).expect("no ConfigureNotify when maximized");
    let (px, py, w, h) = rect(&x, window);
    assert_eq!((last.x, last.y, last.width, last.height), (px, py, w, h), "the last ConfigureNotify is not where the maximized window is");
}

/// X39: sized before it is shown (apps size themselves first): it shows
/// at that size.
#[test]
fn a_size_asked_for_before_mapping_is_kept() {
    let Some(session) = xwm::session() else { return };
    let x = X::new(&session);
    let window = x.window();
    x.conn.configure_window(window, &ConfigureWindowAux::new().width(333).height(222)).unwrap();
    x.map_managed(window);
    until("the size asked for before mapping was not kept", || x.size(window) == (333, 222));
    x.sync();
    assert_eq!(x.size(window), (333, 222), "the size changed after mapping");
}

/// X40: maximized before it is shown: the app is told its final size
/// before it shows, so it does not draw at the wrong size first.
#[test]
fn maximized_before_mapping_gets_its_size_first() {
    let Some(session) = xwm::session() else { return };
    let x = X::new(&session);
    let window = x.window();
    x.set_atoms(window, "_NET_WM_STATE", &MAXIMIZED);
    x.map(window);
    let mut first = None;
    x.wait_event("the window never mapped", |e| match e {
        Event::ConfigureNotify(c) if c.window == window && first.is_none() => {
            first = Some(*c);
            None
        }
        Event::MapNotify(m) if m.window == window => Some(()),
        _ => None,
    });
    until("the window was not maximized", || x.size(window).0 == xwm::SCREEN.0);
    let first = first.expect("no ConfigureNotify before the window mapped");
    assert_eq!((first.width, first.height), x.size(window), "the first size is not the maximized one");
}

/// X41: size hints: a base size and no minimum is the minimum (ICCCM).
#[test]
fn the_base_size_stands_in_for_a_minimum() {
    let Some(session) = xwm::session() else { return };
    let x = X::new(&session);
    let window = x.window();
    let mut hints = WmSizeHints::new();
    hints.base_size = Some((200, 100));
    hints.set_normal_hints(&x.conn, window).unwrap();
    x.map_managed(window);
    // A resize above it is honoured (else refusing every resize passed).
    x.conn.configure_window(window, &ConfigureWindowAux::new().width(310).height(170)).unwrap();
    x.flush();
    until("a resize above the base size was not honoured", || x.size(window) == (310, 170));
    x.conn.configure_window(window, &ConfigureWindowAux::new().width(50).height(40)).unwrap();
    x.flush();
    x.sync();
    until("a resize below the base size was not clamped to it", || x.size(window) == (200, 100));
}

/// X41: a minimum size is kept (Helix clamps requests to the hints).
#[test]
fn the_minimum_size_is_kept() {
    let Some(session) = xwm::session() else { return };
    let x = X::new(&session);
    let window = x.window();
    let mut hints = WmSizeHints::new();
    hints.min_size = Some((220, 120));
    hints.set_normal_hints(&x.conn, window).unwrap();
    x.map_managed(window);
    // A resize above it is honoured (else refusing every resize passed).
    x.conn.configure_window(window, &ConfigureWindowAux::new().width(330).height(180)).unwrap();
    x.flush();
    until("a resize above the minimum size was not honoured", || x.size(window) == (330, 180));
    x.conn.configure_window(window, &ConfigureWindowAux::new().width(50).height(40)).unwrap();
    x.flush();
    x.sync();
    until("a resize below the minimum size was not clamped to it", || x.size(window) == (220, 120));
}

/// X42: a GTK window drawing its own shadow (`_GTK_FRAME_EXTENTS`)
/// maximized: its visible part fills the screen, the shadow beyond it.
#[test]
fn a_maximized_window_puts_its_shadow_off_screen() {
    let Some(session) = xwm::session() else { return };
    let x = X::new(&session);
    let window = x.window();
    // left, right, top, bottom; and no title bar from the window manager.
    x.set32(window, "_GTK_FRAME_EXTENTS", AtomEnum::CARDINAL, &[10, 10, 8, 12]);
    let motif = x.atom("_MOTIF_WM_HINTS");
    x.set32(window, "_MOTIF_WM_HINTS", motif, &[2, 0, 0, 0, 0]);
    x.map_managed(window);
    x.net_wm_state(window, 1, &MAXIMIZED);
    until("the window was not maximized", || x.size(window).0 >= xwm::SCREEN.0);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(rect(&x, window), (-10, -8, xwm::SCREEN.0 + 20, xwm::SCREEN.1 + 20), "the maximized window with its shadow");
}

/// X43: `_NET_WM_SYNC_REQUEST`: an app that takes part is told before
/// each resize, so resizes don't show half-drawn frames.
#[test]
fn resizes_are_announced_to_apps_that_sync() {
    let Some(session) = xwm::session() else { return };
    let x = X::new(&session);
    x11rb::protocol::sync::ConnectionExt::sync_initialize(&x.conn, 3, 1).unwrap().reply().unwrap();
    let counter = x.conn.generate_id().unwrap();
    x11rb::protocol::sync::ConnectionExt::sync_create_counter(&x.conn, counter, x11rb::protocol::sync::Int64 { hi: 0, lo: 0 }).unwrap();
    let window = x.window();
    x.set_atoms(window, "WM_PROTOCOLS", &["WM_DELETE_WINDOW", "_NET_WM_SYNC_REQUEST"]);
    x.set32(window, "_NET_WM_SYNC_REQUEST_COUNTER", AtomEnum::CARDINAL, &[counter]);
    x.map_managed(window);
    std::thread::sleep(Duration::from_millis(300));
    x.drain();
    x.net_wm_state(window, 1, &MAXIMIZED);
    let (wm_protocols, sync) = (x.atom("WM_PROTOCOLS"), x.atom("_NET_WM_SYNC_REQUEST"));
    let mut announced = false;
    x.wait_event("the window was never resized", |e| match e {
        Event::ClientMessage(m) if m.window == window && m.type_ == wm_protocols && m.data.as_data32()[0] == sync => {
            announced = true;
            None
        }
        Event::ConfigureNotify(c) if c.window == window && c.width == xwm::SCREEN.0 => Some(()),
        _ => None,
    });
    assert!(announced, "no _NET_WM_SYNC_REQUEST before the resize");
}

/// X43: an app that says it syncs but never sets its counter (hung, or
/// broken) still gets every resize, the one waiting for it after a short
/// while.
#[test]
fn an_app_that_never_answers_a_sync_request_still_resizes() {
    let Some(session) = xwm::session() else { return };
    let x = X::new(&session);
    x11rb::protocol::sync::ConnectionExt::sync_initialize(&x.conn, 3, 1).unwrap().reply().unwrap();
    let counter = x.conn.generate_id().unwrap();
    x11rb::protocol::sync::ConnectionExt::sync_create_counter(&x.conn, counter, x11rb::protocol::sync::Int64 { hi: 0, lo: 0 }).unwrap();
    let window = x.window();
    x.set_atoms(window, "WM_PROTOCOLS", &["WM_DELETE_WINDOW", "_NET_WM_SYNC_REQUEST"]);
    x.set32(window, "_NET_WM_SYNC_REQUEST_COUNTER", AtomEnum::CARDINAL, &[counter]);
    x.map_managed(window);
    std::thread::sleep(Duration::from_millis(300));
    let normal = x.size(window);
    for round in 0..2 {
        x.net_wm_state(window, 1, &MAXIMIZED);
        until(&format!("round {round}: the window was not maximized"), || x.size(window).0 == xwm::SCREEN.0);
        x.net_wm_state(window, 0, &MAXIMIZED);
        until(&format!("round {round}: the window was not restored"), || x.size(window) == normal);
    }
}

/// X44: `_NET_WM_MOVERESIZE` from an app's own title bar (Steam,
/// Chromium): move (8) moves the window with the pointer; unknown
/// directions are ignored.
#[test]
fn an_app_moves_its_window_from_its_own_title_bar() {
    let Some(mut session) = xwm::session() else { return };
    let x = X::new(&session);
    let window = x.mapped();
    std::thread::sleep(Duration::from_millis(300));
    x.tell_wm(window, "_NET_WM_MOVERESIZE", [0, 0, 42, 1, 1]);
    let (px, py) = x.position(window);
    let (gx, gy) = (i32::from(px) + 50, i32::from(py) + 30);
    session.input(&format!("move {gx} {gy}"));
    session.input("button 272 1");
    x.tell_wm(window, "_NET_WM_MOVERESIZE", [gx as u32, gy as u32, 8, 1, 1]);
    std::thread::sleep(Duration::from_millis(200));
    for step in 1..=10 {
        session.input(&format!("move {} {}", gx + step * 10, gy + step * 5));
    }
    session.input("button 272 0");
    until("the window did not follow the pointer", || x.position(window) == (px + 100, py + 50));
}

/// Moves the touch point down at `(gx, gy)` by `(dx, dy)` in ten steps and
/// lifts it. The app's `_NET_WM_MOVERESIZE` reaches the window manager on
/// another connection than the touch: the first step is repeated until
/// the window changes (the move or resize has begun).
fn touch_drag(session: &mut helix_test_support::headless::HeadlessSession, x: &X, window: Window, (gx, gy): (i32, i32), (dx, dy): (i32, i32)) {
    let before = rect(x, window);
    let first = format!("touch move {} {}", gx + dx / 10, gy + dy / 10);
    until("the window did not follow the finger's first step", || {
        session.input(&first);
        rect(x, window) != before
    });
    for step in 2..=10 {
        session.input(&format!("touch move {} {}", gx + step * dx / 10, gy + step * dy / 10));
    }
    session.input("touch up");
}

/// X126: `_NET_WM_MOVERESIZE` from a touch on an app's own title bar
/// (GTK, Chromium and Firefox on a touch screen): the window follows the
/// finger.
#[test]
fn an_app_moves_its_window_by_touch() {
    let Some(mut session) = xwm::session() else { return };
    let x = X::new(&session);
    let window = x.mapped();
    x.sync();
    let (px, py) = x.position(window);
    let (gx, gy) = (i32::from(px) + 50, i32::from(py) + 30);
    session.input(&format!("touch down {gx} {gy}"));
    x.tell_wm(window, "_NET_WM_MOVERESIZE", [gx as u32, gy as u32, 8, 1, 1]);
    touch_drag(&mut session, &x, window, (gx, gy), (100, 50));
    until("the window did not follow the finger", || x.position(window) == (px + 100, py + 50));
}

/// X139: `_NET_WM_MOVERESIZE` resizes (directions 0-7) started from a
/// touch on an app's own border (GTK, Chromium and Firefox on a touch
/// screen): the edge follows the finger, the opposite edge stays put.
#[test]
fn an_app_resizes_its_window_by_touch() {
    let Some(mut session) = xwm::session() else { return };
    let x = X::new(&session);
    let window = x.mapped();
    x.sync();
    let (px, py) = x.position(window);
    let (w, h) = x.size(window);
    // Bottom right (4): the window grows by what the finger moved.
    let (gx, gy) = (i32::from(px) + i32::from(w) - 3, i32::from(py) + i32::from(h) - 3);
    session.input(&format!("touch down {gx} {gy}"));
    x.tell_wm(window, "_NET_WM_MOVERESIZE", [gx as u32, gy as u32, 4, 1, 1]);
    touch_drag(&mut session, &x, window, (gx, gy), (60, 40));
    until("the bottom right corner did not follow the finger", || x.size(window) == (w + 60, h + 40) && x.position(window) == (px, py));
    let (w, h) = (w + 60, h + 40);
    // Top left (0): the bottom right corner stays where it is.
    let (gx, gy) = (i32::from(px) + 3, i32::from(py) + 3);
    session.input(&format!("touch down {gx} {gy}"));
    x.tell_wm(window, "_NET_WM_MOVERESIZE", [gx as u32, gy as u32, 0, 1, 1]);
    touch_drag(&mut session, &x, window, (gx, gy), (30, 20));
    until("the top left corner did not follow the finger", || x.size(window) == (w - 30, h - 20) && x.position(window) == (px + 30, py + 20));
}

/// X75 (S16): X11 coordinates at an Xwayland scale (Helix scales Xwayland
/// on HiDPI screens; always by a whole number, see `xwayland_scale`):
/// the X screen is that much bigger, and the pointer and windows agree
/// on where things are, both ways.
#[test]
fn coordinates_at_an_xwayland_scale_of_two() {
    // Older Xwayland (23.2, as on Ubuntu 24.04) doesn't scale its screen
    // for the compositor.
    if !xwm::xwayland_at_least(24, 1) {
        eprintln!("Xwayland older than 24.1; skipped");
        return;
    }
    let comp = std::path::PathBuf::from(env!("CARGO_BIN_EXE_helix-comp"));
    let settings = "[org/gnome/mutter/wayland]\nxwayland-scaling-factor=2.0\n";
    let options = helix_test_support::headless::Options { comp: &comp, shell: None, size: (u32::from(xwm::SCREEN.0), u32::from(xwm::SCREEN.1)), settings, env: Vec::new() };
    let Some(mut session) = helix_test_support::headless::HeadlessSession::start(options) else { return };
    if common::no_xwayland(&session) {
        return;
    }
    let x = X::new(&session);
    until("the X screen never became twice as big", || {
        let g = x.conn.get_geometry(x.root).unwrap().reply().unwrap();
        (g.width, g.height) == (xwm::SCREEN.0 * 2, xwm::SCREEN.1 * 2)
    });
    // A menu at an X position, and the pointer moved on the screen.
    let menu = x.create_with(600, 400, 200, 200, x11rb::protocol::xproto::CreateWindowAux::new().override_redirect(1));
    let events = x11rb::protocol::xproto::EventMask::STRUCTURE_NOTIFY | x11rb::protocol::xproto::EventMask::ENTER_WINDOW | x11rb::protocol::xproto::EventMask::LEAVE_WINDOW | x11rb::protocol::xproto::EventMask::POINTER_MOTION;
    x.conn.change_window_attributes(menu, &x11rb::protocol::xproto::ChangeWindowAttributesAux::new().event_mask(events)).unwrap();
    x.conn.map_window(menu).unwrap();
    x.flush();
    std::thread::sleep(Duration::from_millis(300));
    // Screen (350, 250) is X (700, 500): inside the menu.
    session.input("move 350 250");
    let (rx, ry) = x.wait_event("the menu never got the pointer", |e| match e {
        Event::EnterNotify(n) if n.event == menu => Some((n.root_x, n.root_y)),
        Event::MotionNotify(n) if n.event == menu => Some((n.root_x, n.root_y)),
        _ => None,
    });
    assert_eq!((rx, ry), (700, 500), "the pointer at screen (350, 250) is at X {:?}", (rx, ry));
    // Screen (290, 190) is X (580, 380): outside it.
    x.events_for(Duration::from_millis(100));
    session.input("move 290 190");
    x.wait_event("the menu never lost the pointer", |e| match e {
        Event::LeaveNotify(n) if n.event == menu => Some(()),
        _ => None,
    });
    // A managed window is where the window manager says, in X pixels.
    let window = x.window();
    x.map_managed(window);
    let (px, py) = x.position(window);
    let (w, h) = x.size(window);
    assert_eq!((w, h), (200, 100), "the window's size in X pixels");
    assert!(px % 2 == 0 && py % 2 == 0, "a managed window at an odd X position {:?} at scale 2", (px, py));
}

/// #233: at an Xwayland scale of 2 an odd X size has no exact logical
/// one; a window keeps the odd size it was made with and the odd size it
/// asks for (not rounded to an even neighbor, which picky apps answer by
/// asking again).
#[test]
fn odd_sizes_survive_an_xwayland_scale_of_two() {
    if common::known_failure(&[common::Xwm::Smithay], "odd X sizes are rounded through logical pixels at a scale of 2 (#233)") {
        return;
    }
    if !xwm::xwayland_at_least(24, 1) {
        eprintln!("Xwayland older than 24.1; skipped");
        return;
    }
    let comp = std::path::PathBuf::from(env!("CARGO_BIN_EXE_helix-comp"));
    let settings = "[org/gnome/mutter/wayland]\nxwayland-scaling-factor=2.0\n";
    let options = helix_test_support::headless::Options { comp: &comp, shell: None, size: (u32::from(xwm::SCREEN.0), u32::from(xwm::SCREEN.1)), settings, env: Vec::new() };
    let Some(session) = helix_test_support::headless::HeadlessSession::start(options) else { return };
    if common::no_xwayland(&session) {
        return;
    }
    let x = X::new(&session);
    until("the X screen never became twice as big", || {
        let g = x.conn.get_geometry(x.root).unwrap().reply().unwrap();
        (g.width, g.height) == (xwm::SCREEN.0 * 2, xwm::SCREEN.1 * 2)
    });
    let window = x.create((10, 10), (251, 151));
    x.map_managed(window);
    until("the window didn't keep its odd size when shown", || x.size(window) == (251, 151));
    x.conn.configure_window(window, &ConfigureWindowAux::new().width(301).height(201)).unwrap();
    x.flush();
    until("the window didn't get the odd size it asked for", || x.size(window) == (301, 201));
}

/// X145: a new window bigger than the work area, its title bar counted
/// (Chrome's first window on X11, as tall as the screen), is made to fit
/// and shown inside it, as mutter does (#357); never smaller than its own
/// minimum size.
#[test]
fn a_new_window_bigger_than_the_work_area_is_made_to_fit() {
    use common::xwm::SCREEN;
    const TITLE_H: i16 = 34;
    let Some(session) = xwm::session() else { return };
    let x = X::new(&session);
    let (w, h) = (SCREEN.0 as i16, SCREEN.1 as i16);
    let tall = x.create((0, 0), (300, 700));
    x.map_managed(tall);
    let fits = |window: Window| {
        let ((px, py), (pw, ph)) = (x.position(window), x.size(window));
        px >= 0 && py >= TITLE_H && px + pw as i16 <= w && py + ph as i16 <= h
    };
    until("the window as tall as the screen was not made to fit below its title bar", || x.size(tall) == (300, (h - TITLE_H) as u16) && fits(tall));
    let wide = x.create((0, 0), (1000, 200));
    x.map_managed(wide);
    until("the window wider than the screen was not made to fit", || x.size(wide) == (w as u16, 200) && fits(wide));
    // Its minimum size is more than there is room for: kept.
    let big = x.create((0, 0), (300, 650));
    let mut hints = WmSizeHints::new();
    hints.min_size = Some((300, 650));
    hints.set_normal_hints(&x.conn, big).unwrap();
    x.map_managed(big);
    x.sync();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(x.size(big), (300, 650), "made smaller than its minimum size");
}
