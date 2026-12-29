//! Leaving full screen takes an X11 window back to what it was when it
//! went full screen (#355, as mutter and KWin): a maximized window is
//! maximized again (Chrome on X11, F11 twice), one that wasn't comes back
//! to its own size and place.
//!
//! Both window managers. Needs `dbus-daemon` and Xwayland; skipped
//! otherwise.

mod common;

use std::time::{Duration, Instant};

use common::xwm::{self, until, X};

const MAXIMIZED: [&str; 2] = ["_NET_WM_STATE_MAXIMIZED_VERT", "_NET_WM_STATE_MAXIMIZED_HORZ"];

fn maximized(x: &X, window: u32) -> bool {
    MAXIMIZED.iter().all(|s| x.has_state(window, s))
}

/// Wait until `window` is at `want` (place, size), or fail with `what`
/// and where it is.
fn at(x: &X, window: u32, want: ((i16, i16), (u16, u16)), what: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let now = (x.position(window), x.size(window));
        if now == want {
            return;
        }
        assert!(Instant::now() < deadline, "{what}: at {now:?}, not {want:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn leaving_full_screen_goes_back_to_maximized() {
    let Some(session) = xwm::session() else { return };
    let x = X::new(&session);
    let window = x.mapped();
    let floating = (x.position(window), x.size(window));
    x.net_wm_state(window, 1, &MAXIMIZED);
    until("the window was not maximized", || maximized(&x, window));
    until("the maximized window did not grow", || x.size(window) != floating.1);
    let filled = (x.position(window), x.size(window));
    x.net_wm_state(window, 1, &["_NET_WM_STATE_FULLSCREEN"]);
    until("the window did not go full screen", || x.has_state(window, "_NET_WM_STATE_FULLSCREEN"));
    x.net_wm_state(window, 0, &["_NET_WM_STATE_FULLSCREEN"]);
    until("the window did not leave full screen", || !x.has_state(window, "_NET_WM_STATE_FULLSCREEN"));
    until("not maximized again after full screen", || maximized(&x, window));
    at(&x, window, filled, "not back at the maximized size and place");
    // Unmaximized now, then full screen and back: its own size and place.
    x.net_wm_state(window, 0, &MAXIMIZED);
    until("the window was not unmaximized", || !maximized(&x, window) && (x.position(window), x.size(window)) == floating);
    x.net_wm_state(window, 1, &["_NET_WM_STATE_FULLSCREEN"]);
    until("the window did not go full screen", || x.has_state(window, "_NET_WM_STATE_FULLSCREEN"));
    x.net_wm_state(window, 0, &["_NET_WM_STATE_FULLSCREEN"]);
    until("the window did not leave full screen", || !x.has_state(window, "_NET_WM_STATE_FULLSCREEN"));
    at(&x, window, floating, "not back at its own size and place");
    assert!(!maximized(&x, window), "maximized after full screen from unmaximized");
}
