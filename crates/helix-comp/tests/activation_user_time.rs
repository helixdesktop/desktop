//! Activation tokens last by user time, not a fixed lifetime
//! (helixdesktop/spec `contracts/wayland/README.md`, "Windows wanting
//! attention"; helixdesktop/desktop#327): a token the shell made for a
//! launch still activates the app's window long after (a slow app's
//! first window), unless the user pressed in another app's window since;
//! two minutes is the most it lasts. The app with the focused window
//! activates another of its own windows without a good token.
//!
//! The activation clock runs 40 times faster here
//! (`HELIX_ACTIVATION_CLOCK_SCALE`): 400 ms are 16 s, 3.2 s are 128 s.
//!
//! Runs the real `helix-comp` headless with the test as its shell; needs
//! `dbus-daemon` and Xwayland (as every headless session), skipped
//! otherwise.

mod common;

use std::time::Duration;

use common::xwm::{self, Shell};
use helix_test_support::headless::HeadlessSession;

const SCALE: u32 = 40;

/// On the activation clock, `secs` seconds from now.
fn wait(secs: u64) {
    std::thread::sleep(Duration::from_secs(secs) / SCALE);
}

/// A session with the test as its shell, the activation clock scaled.
fn start(name: &str) -> Option<(HeadlessSession, Shell)> {
    let env = vec![("RUST_LOG".to_owned(), "info,helix_comp=debug".to_owned()), ("HELIX_ACTIVATION_CLOCK_SCALE".to_owned(), SCALE.to_string())];
    xwm::session_with_shell_env(name, env)
}

/// The window the user works in, `user`, and the launched app's,
/// `app`, mapped after it; then the user clicks into `user` (the app has
/// no focus).
struct Scene {
    user: common::Client,
    user_window: common::Toplevel,
    app: common::Client,
    app_window: common::Toplevel,
    app_id: u32,
}

fn titled(c: &mut common::Client, title: &str, size: (i32, i32)) -> common::Toplevel {
    let title = title.to_owned();
    c.toplevel(size, move |_, t| t.toplevel.set_title(title)).0
}

fn scene(session: &mut HeadlessSession, shell: &mut Shell) -> Scene {
    // Wide and tall: whatever is on top, some of each is uncovered.
    let mut user = common::connect(session);
    let user_window = titled(&mut user, "user", (300, 450));
    let mut app = common::connect(session);
    let app_window = titled(&mut app, "app", (700, 120));
    let app_id = shell.window("app").id;
    shell.window("user");
    click(session, &mut user, &user_window);
    let user_surface = user_window.surface.clone();
    user.until("the click did not focus the user's window", |s| s.keyboard.as_ref() == Some(&user_surface));
    Scene { user, user_window, app, app_window, app_id }
}

fn click(session: &mut HeadlessSession, c: &mut common::Client, window: &common::Toplevel) {
    let (x, y) = common::point_over(session, c, &window.surface, (i32::from(xwm::SCREEN.0), i32::from(xwm::SCREEN.1)));
    session.input(&format!("click {x} {y}"));
    c.roundtrip();
}

fn wants_attention(shell: &mut Shell, scene: &mut Scene, what: &str) {
    let id = scene.app_id;
    shell.until(&format!("{what}: the app's window does not want attention"), |s| s.attention.contains(&id));
    assert_eq!(scene.user.focused().as_ref(), Some(&scene.user_window.surface), "{what}: focus left the user's window");
}

/// A launch token used 16 s after it was made, the user having done
/// nothing in between: the window gets focus, and does not want
/// attention.
#[test]
fn a_slow_launch_still_takes_focus() {
    let Some((mut session, mut shell)) = start("activation-slow-launch") else { return };
    let mut scene = scene(&mut session, &mut shell);
    let token = shell.launch_token(Some("app.desktop"));
    wait(16);
    scene.app.activate_token(token, &scene.app_window.surface);
    let id = scene.app_id;
    shell.until("the app's window did not get focus", |s| s.focused == Some(id));
    assert_eq!(scene.app.focused().as_ref(), Some(&scene.app_window.surface), "the app has no keyboard focus");
    assert!(!shell.state.attention.contains(&id), "the activated window wants attention");
    let log = session.log();
    assert!(!log.contains("activation refused"), "{log}");
    assert!(!log.contains("panicked"), "{log}");
}

/// A click in another app's window after the token was made: the
/// activation is refused, and says why.
#[test]
fn a_click_elsewhere_refuses_the_launch_token() {
    let Some((mut session, mut shell)) = start("activation-click-elsewhere") else { return };
    let mut scene = scene(&mut session, &mut shell);
    let token = shell.launch_token(Some("app.desktop"));
    wait(5);
    click(&mut session, &mut scene.user, &scene.user_window);
    wait(5);
    scene.app.activate_token(token, &scene.app_window.surface);
    wants_attention(&mut shell, &mut scene, "a click elsewhere since the token");
    let log = session.log();
    assert!(log.contains("activation refused") && log.contains("interacted with another app"), "{log}");
}

/// Two minutes is the most a token lasts.
#[test]
fn tokens_expire_after_two_minutes() {
    let Some((mut session, mut shell)) = start("activation-cap") else { return };
    let mut scene = scene(&mut session, &mut shell);
    let token = shell.launch_token(Some("app.desktop"));
    wait(128);
    scene.app.activate_token(token, &scene.app_window.surface);
    wants_attention(&mut shell, &mut scene, "a token two minutes old");
    let log = session.log();
    assert!(log.contains("activation refused") && log.contains("expired ("), "{log}");
}

/// The app with the focused window activates another of its windows
/// with a token not for any press (serial 0 or none): it gets focus. An
/// app without focus doing the same only wants attention
/// (`activation_focus.rs`).
#[test]
fn the_focused_app_activates_its_own_window() {
    let Some((mut session, mut shell)) = start("activation-self") else { return };
    let mut app = common::connect(&session);
    let first = titled(&mut app, "first", (700, 120));
    let second = titled(&mut app, "second", (300, 450));
    shell.window("first");
    click(&mut session, &mut app, &second);
    let second_surface = second.surface.clone();
    app.until("the click did not focus the second window", |s| s.keyboard.as_ref() == Some(&second_surface));
    for (what, from, serial) in [("no surface, no serial", None, None), ("serial 0", Some(&second.surface), Some(0))] {
        let token = app.token(from, serial);
        app.activate_token(token, &first.surface);
        assert_eq!(app.focused().as_ref(), Some(&first.surface), "the focused app's token with {what} did not activate its other window");
        // Back to the second window for the next round.
        let token = app.token(None, None);
        app.activate_token(token, &second.surface);
        assert_eq!(app.focused().as_ref(), Some(&second.surface), "{what}: the second window did not get focus back");
    }
    let log = session.log();
    assert!(!log.contains("activation refused"), "{log}");
    assert!(!log.contains("panicked"), "{log}");
}
