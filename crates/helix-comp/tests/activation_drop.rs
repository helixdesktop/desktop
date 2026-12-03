//! A drop is a user interaction with the app that takes it
//! (helixdesktop/spec `contracts/wayland/README.md`, "Windows wanting
//! attention"; helixdesktop/desktop#329): an app dropped on (Telegram,
//! taking a file dragged from Files) that asks to be activated right
//! after gets focus, though the user's latest press went to the drag's
//! source. Not too late, not after another press, not without a drop.
//!
//! The activation clock runs twice as fast here
//! (`HELIX_ACTIVATION_CLOCK_SCALE`): the 5 s after a drop are 2.5 s.
//!
//! Runs the real `helix-comp` headless with the test as its shell; needs
//! `dbus-daemon` and Xwayland (as every headless session), skipped
//! otherwise.

mod common;

use std::time::Duration;

use common::xwm::{self, Shell};
use helix_test_support::headless::HeadlessSession;
use wayland_client::protocol::wl_data_device_manager::DndAction;

const SCALE: u32 = 2;
const BTN_LEFT: u32 = 0x110;
const MIME: &str = "text/plain;charset=utf-8";
/// The headless screen (`xwm::SCREEN`).
const SCREEN: (i32, i32) = (800, 600);

/// On the activation clock, `secs` seconds from now.
fn wait(secs: u64) {
    std::thread::sleep(Duration::from_secs(secs) / SCALE);
}

/// The drag's source app and window, the drop target's, its id in the
/// shell, and the serial of the drag's `wl_data_device.enter` there.
struct Scene {
    session: HeadlessSession,
    shell: Shell,
    source: common::Client,
    from: common::Toplevel,
    target: common::Client,
    to: common::Toplevel,
    to_id: u32,
    enter: u32,
}

fn titled(c: &mut common::Client, title: &str, size: (i32, i32)) -> common::Toplevel {
    let title = title.to_owned();
    c.toplevel(size, move |_, t| t.toplevel.set_title(title)).0
}

/// The source app drags from its window onto the target's; the target
/// takes the drop when `take`, else the drag ends without one.
fn drag(name: &str, take: bool) -> Option<Scene> {
    let env = vec![("RUST_LOG".to_owned(), "info,helix_comp=debug".to_owned()), ("HELIX_ACTIVATION_CLOCK_SCALE".to_owned(), SCALE.to_string())];
    let (mut session, mut shell) = xwm::session_with_shell_env(name, env)?;
    // The target first and larger, so the source (on top, and raised by
    // the press anyway) leaves part of it uncovered.
    let mut target = common::connect(&session);
    let to = titled(&mut target, "target", (500, 400));
    let mut source = common::connect(&session);
    let from = titled(&mut source, "source", (150, 100));
    let to_id = shell.window("target").id;
    shell.window("source");
    let over_target = common::point_over(&mut session, &mut target, &to.surface, SCREEN);
    let start = common::point_over(&mut session, &mut source, &from.surface, SCREEN);

    session.input(&format!("button {BTN_LEFT} 1"));
    source.until("the source window never got the press", |s| s.press.is_some());
    let from_surface = from.surface.clone();
    source.until("the press did not focus the source window", |s| s.keyboard.as_ref() == Some(&from_surface));
    let press = source.state.press.unwrap();
    source.drag(MIME, b"dropped", &from.surface, press);
    for i in 1..=8 {
        let x = start.0 + (over_target.0 - start.0) * i / 8;
        let y = start.1 + (over_target.1 - start.1) * i / 8;
        session.input(&format!("move {x} {y}"));
        std::thread::sleep(Duration::from_millis(20));
    }
    target.until("the target window was never offered the drag", |s| s.dnd.is_some());
    let (offer, _, enter) = target.state.dnd.clone().unwrap();
    if take {
        offer.accept(enter, Some(MIME.to_owned()));
        offer.set_actions(DndAction::Copy, DndAction::Copy);
        target.roundtrip();
        session.input(&format!("move {} {}", over_target.0 + 1, over_target.1 + 1));
        source.until("the target never took the drag", |s| s.source_action == Some(DndAction::Copy));
    }
    session.input(&format!("button {BTN_LEFT} 0"));
    if take {
        target.until("the drag was never dropped on the target window", |s| s.dropped);
    } else {
        source.until("the drag not taken was not cancelled", |s| s.source_ended == Some("cancelled"));
        assert!(!target.state.dropped, "a drag not taken was dropped");
    }
    Some(Scene { session, shell, source, from, target, to, to_id, enter })
}

/// The target's activation took focus, and its window doesn't want
/// attention.
fn took_focus(scene: &mut Scene) {
    let id = scene.to_id;
    scene.shell.until("the drop target did not get focus", |s| s.focused == Some(id));
    assert_eq!(scene.target.focused().as_ref(), Some(&scene.to.surface), "the drop target has no keyboard focus");
    assert!(!scene.shell.state.attention.contains(&id), "the activated drop target wants attention");
    let log = scene.session.log();
    assert!(log.contains("activation granted after a drop"), "{log}");
    assert!(!log.contains("activation refused"), "{log}");
    assert!(!log.contains("panicked"), "{log}");
}

/// The target's activation was refused: it wants attention, and the
/// source keeps focus.
fn refused(scene: &mut Scene, what: &str) {
    let id = scene.to_id;
    scene.shell.until(&format!("{what}: the drop target does not want attention"), |s| s.attention.contains(&id));
    assert_eq!(scene.source.focused().as_ref(), Some(&scene.from.surface), "{what}: focus left the source window");
    let log = scene.session.log();
    assert!(log.contains("activation refused"), "{log}");
    assert!(!log.contains("activation granted after a drop"), "{log}");
}

/// The target asks for a token from its window with the serial of the
/// drag's `enter` (as Qt does), and activates: it gets focus.
#[test]
fn a_drop_target_activating_with_the_enter_serial_takes_focus() {
    let Some(mut scene) = drag("activation-drop-enter", true) else { return };
    let token = scene.target.token(Some(&scene.to.surface), Some(scene.enter));
    scene.target.activate_token(token, &scene.to.surface);
    took_focus(&mut scene);
}

/// The same with a token naming no surface and no serial.
#[test]
fn a_drop_target_activating_with_a_bare_token_takes_focus() {
    let Some(mut scene) = drag("activation-drop-bare", true) else { return };
    let token = scene.target.token(None, None);
    scene.target.activate_token(token, &scene.to.surface);
    took_focus(&mut scene);
}

/// Six seconds after the drop is too late.
#[test]
fn a_drop_target_activating_late_is_refused() {
    let Some(mut scene) = drag("activation-drop-late", true) else { return };
    wait(6);
    let token = scene.target.token(Some(&scene.to.surface), Some(scene.enter));
    scene.target.activate_token(token, &scene.to.surface);
    refused(&mut scene, "six seconds after the drop");
}

/// A press in the source's window between the drop and the activation
/// ends what the drop allowed.
#[test]
fn a_press_after_the_drop_refuses_its_target() {
    let Some(mut scene) = drag("activation-drop-press", true) else { return };
    let (x, y) = common::point_over(&mut scene.session, &mut scene.source, &scene.from.surface, SCREEN);
    scene.source.state.press = None;
    scene.session.input(&format!("click {x} {y}"));
    scene.source.until("the source window never got the click", |s| s.press.is_some());
    let token = scene.target.token(Some(&scene.to.surface), Some(scene.enter));
    scene.target.activate_token(token, &scene.to.surface);
    refused(&mut scene, "a press in the source after the drop");
}

/// A drag the target didn't take ends without a drop: no grant.
#[test]
fn a_drag_without_a_drop_grants_nothing() {
    let Some(mut scene) = drag("activation-drop-none", false) else { return };
    let token = scene.target.token(Some(&scene.to.surface), Some(scene.enter));
    scene.target.activate_token(token, &scene.to.surface);
    refused(&mut scene, "no drop");
}
