//! The X11 window manager fails to start (#270; catalog X141): there is no
//! other to fall back to since Smithay's was removed (#191), so the
//! compositor says why and goes on without X11 apps: no X display is
//! announced, Xwayland isn't started again, and Wayland apps run.
//!
//! The failure is injected with `HELIX_XWM_FAIL_START=1` (debug builds
//! only): the window manager fails partway through becoming the window
//! manager.

use std::os::unix::net::UnixStream;
use std::time::Duration;

use helix_test_support::headless::{HeadlessSession, Options};
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::wl_registry;
use wayland_client::{Connection, Dispatch, QueueHandle};

struct State;

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(_: &mut Self, _: &wl_registry::WlRegistry, _: wl_registry::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}

#[test]
fn wayland_apps_run_when_the_window_manager_fails_to_start() {
    let comp = std::path::PathBuf::from(env!("CARGO_BIN_EXE_helix-comp"));
    let env = vec![("HELIX_XWM_FAIL_START".to_owned(), "1".to_owned())];
    // Without Xwayland installed there is no window manager to fail; the
    // X11 jobs (HELIX_REQUIRE_X11=1) have it.
    let installed = std::env::var_os("PATH").is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join("Xwayland").is_file()));
    if !installed {
        assert!(!std::env::var("HELIX_REQUIRE_X11").is_ok_and(|v| v == "1"), "no Xwayland, and HELIX_REQUIRE_X11=1");
        eprintln!("no Xwayland in this environment; skipped");
        return;
    }
    let Some(session) = HeadlessSession::start(Options { comp: &comp, shell: None, size: (1280, 720), settings: "", env }) else { return };

    // The log says why, once.
    assert!(session.wait_for_log("cannot manage Xwayland windows; X11 apps will not run", Duration::from_secs(10)), "no failure in the log:\n{}", session.log());
    let log = session.log();
    let line = log.lines().find(|l| l.contains("cannot manage Xwayland windows")).unwrap_or_default();
    assert!(line.contains("HELIX_XWM_FAIL_START"), "the reason is logged: {line}");
    // No other window manager, no second try.
    assert!(!log.contains("falling back") && !log.contains("Xwayland ready"), "no fallback:\n{log}");
    assert!(session.x_display.is_empty(), "no X display is announced: {:?}", session.x_display);

    // Wayland apps connect and see the compositor's globals; the Xwayland
    // shell isn't among them (Xwayland alone sees it).
    let conn = Connection::from_socket(UnixStream::connect(&session.wayland_display).unwrap()).unwrap();
    let (globals, _queue) = registry_queue_init::<State>(&conn).expect("the registry");
    let names: Vec<String> = globals.contents().clone_list().into_iter().map(|g| g.interface).collect();
    assert!(names.iter().any(|n| n == "wl_compositor"), "{names:?}");
    assert!(!names.iter().any(|n| n == "xwayland_shell_v1"), "{names:?}");

    // Still so a while later.
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(session.log().matches("cannot manage Xwayland windows").count(), 1, "tried again:\n{}", session.log());
}
