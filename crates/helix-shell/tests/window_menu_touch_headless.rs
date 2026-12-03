//! The window menu by touch, end to end (helixdesktop/spec
//! `contracts/wayland/README.md`, "Window frames";
//! helixdesktop/desktop#299): in a headless Helix session (helix-comp
//! with helix-shell, scratch home, private bus) a long press on the title
//! bar Helix draws around an X11 window opens the window menu at the
//! finger, as GTK's `GtkGestureLongPress` and mutter's frames do; a tap
//! on an entry chooses it ("Always on Top", "Minimize") and a tap beside
//! the menu closes it, choosing nothing.
//!
//! The menu's entries are found from the shell's debug log ("menu
//! shown"). Needs helix-comp built next to this test and Xwayland;
//! skipped otherwise. Run in CI's x11 jobs, under both X11 window
//! managers.

use std::time::{Duration, Instant};

use helix_test_support::headless::{sibling_binary, HeadlessSession, Options};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConfigureWindowAux, ConnectionExt, CreateWindowAux, PropMode, Window, WindowClass};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

/// Helix's title bar height (`helix_comp::frames::TITLE_H`).
const TITLE_H: i32 = 34;

/// The entries of the `nth` (0-based) "menu shown" line, waiting for it:
/// (label, center).
fn menu_shown(session: &HeadlessSession, nth: usize) -> Vec<(String, (i32, i32))> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let log = session.log();
        if let Some(line) = log.lines().filter(|l| l.contains("menu shown")).nth(nth) {
            return line
                .split_whitespace()
                .map(|w| w.trim_matches(|c| c == '"' || c == '\''))
                .map(|w| w.strip_prefix("entries=").unwrap_or(w).trim_matches('"'))
                .filter_map(|w| {
                    let (label, rect) = w.split_once('@')?;
                    let n: Vec<i32> = rect.split(',').map(|v| v.parse().ok()).collect::<Option<_>>()?;
                    (n.len() == 4).then(|| (label.replace('_', " "), (n[0] + n[2] / 2, n[1] + n[3] / 2)))
                })
                .collect();
        }
        assert!(Instant::now() < deadline, "no menu shown ({nth}):\n{log}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn count(session: &HeadlessSession, what: &str) -> usize {
    session.log().lines().filter(|l| l.contains(what)).count()
}

fn center(entries: &[(String, (i32, i32))], label: &str) -> (i32, i32) {
    entries.iter().find(|(l, _)| l == label).unwrap_or_else(|| panic!("no {label} in {entries:?}")).1
}

fn until(what: &str, session: &HeadlessSession, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "{what}:\n{}", session.log());
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn atom(conn: &RustConnection, name: &str) -> u32 {
    conn.intern_atom(false, name.as_bytes()).unwrap().reply().unwrap().atom
}

/// `WM_STATE`'s state (1 normal, 3 iconic).
fn wm_state(conn: &RustConnection, window: Window) -> Option<u32> {
    let wm_state = atom(conn, "WM_STATE");
    let reply = conn.get_property(false, window, wm_state, wm_state, 0, 2).ok()?.reply().ok()?;
    let state = reply.value32()?.next();
    state
}

fn has_state(conn: &RustConnection, window: Window, state: &str) -> bool {
    let (net, want) = (atom(conn, "_NET_WM_STATE"), atom(conn, state));
    conn.get_property(false, window, net, AtomEnum::ATOM, 0, 64)
        .ok()
        .and_then(|c| c.reply().ok())
        .is_some_and(|r| r.value32().is_some_and(|mut v| v.any(|a| a == want)))
}

fn long_press(session: &mut HeadlessSession, (x, y): (i32, i32), nth: usize) -> Vec<(String, (i32, i32))> {
    session.input(&format!("touch down {x} {y}"));
    let entries = menu_shown(session, nth);
    session.input("touch up");
    // (The menu takes the next touch once drawn.)
    std::thread::sleep(Duration::from_millis(300));
    entries
}

fn tap(session: &mut HeadlessSession, (x, y): (i32, i32)) {
    session.input(&format!("touch down {x} {y}\ntouch up"));
}

#[test]
fn window_menu_by_touch() {
    let Some(comp) = sibling_binary("helix-comp") else {
        eprintln!("helix-comp is not built next to this test; skipped");
        return;
    };
    let shell = std::path::PathBuf::from(env!("CARGO_BIN_EXE_helix-shell"));
    let settings = "[org/gnome/desktop/interface]\nenable-hot-corners=false\n";
    let env = vec![("RUST_LOG".to_owned(), "info,helix_shell::ui::window_menu=debug,helix_comp::compositor::frames=debug".to_owned())];
    let Some(mut session) = HeadlessSession::start(Options { comp: &comp, shell: Some(&shell), size: (1280, 800), settings, env }) else { return };
    if session.x_display.is_empty() {
        // CI's x11 jobs must not pass with nothing tested.
        assert_ne!(std::env::var("HELIX_REQUIRE_X11").as_deref(), Ok("1"), "no Xwayland, and HELIX_REQUIRE_X11=1:\n{}", session.log());
        eprintln!("no Xwayland; skipped");
        return;
    }
    assert!(session.wait_for_log("namespace=\"helix-panel\"", Duration::from_secs(30)), "the shell's panel:\n{}", session.log());

    std::env::set_var("XAUTHORITY", &session.x_authority);
    let (conn, screen) = x11rb::connect(Some(&session.x_display)).expect("connect to Xwayland");
    let root = conn.setup().roots[screen].root;
    let window = conn.generate_id().unwrap();
    conn.create_window(x11rb::COPY_DEPTH_FROM_PARENT, window, root, 300, 300, 400, 300, 0, WindowClass::INPUT_OUTPUT, x11rb::COPY_FROM_PARENT, &CreateWindowAux::new().background_pixel(0x336699))
        .unwrap();
    conn.change_property8(PropMode::REPLACE, window, atom(&conn, "_NET_WM_NAME"), atom(&conn, "UTF8_STRING"), b"Touched").unwrap();
    conn.map_window(window).unwrap();
    conn.flush().unwrap();
    until("the window manager never managed the window", &session, || wm_state(&conn, window) == Some(1));
    conn.configure_window(window, &ConfigureWindowAux::new().x(300).y(300)).unwrap();
    conn.flush().unwrap();
    std::thread::sleep(Duration::from_millis(500));
    let geometry = conn.get_geometry(window).unwrap().reply().unwrap();
    let translated = conn.translate_coordinates(window, root, 0, 0).unwrap().reply().unwrap();
    let (wx, wy) = (i32::from(translated.dst_x), i32::from(translated.dst_y));
    assert_eq!(geometry.width, 400);
    let finger = (wx + 100, wy - TITLE_H / 2);

    // A long press: the window menu at the finger.
    let entries = long_press(&mut session, finger, 0);
    assert!(session.log().contains("title bar long press"), "{}", session.log());
    let (mx, my) = center(&entries, "Minimize");
    assert!((finger.0..finger.0 + 300).contains(&mx) && (finger.1..finger.1 + 60).contains(&my), "below and right of the finger {finger:?}: {entries:?}");
    // A tap on "Always on Top" chooses it.
    tap(&mut session, center(&entries, "Always on Top"));
    until("a tap on Always on Top did not keep the window above", &session, || has_state(&conn, window, "_NET_WM_STATE_ABOVE"));

    // A tap beside the menu closes it, choosing nothing.
    let entries = long_press(&mut session, finger, 1);
    let closed = count(&session, "menu closed");
    tap(&mut session, (1100, 700));
    until("a tap beside the menu did not close it", &session, || count(&session, "menu closed") > closed);
    // Where "Minimize" was is the window's now.
    tap(&mut session, center(&entries, "Minimize"));
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(wm_state(&conn, window), Some(1), "a tap after the menu closed minimized the window");

    // A tap on "Minimize" minimizes the window.
    let entries = long_press(&mut session, finger, 2);
    tap(&mut session, center(&entries, "Minimize"));
    until("a tap on Minimize did not minimize the window", &session, || wm_state(&conn, window) == Some(3));
}
