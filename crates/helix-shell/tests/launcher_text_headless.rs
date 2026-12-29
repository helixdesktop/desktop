//! The launcher's search field is a text box (helixdesktop/desktop#322),
//! end to end: a headless Helix session (helix-comp with helix-shell,
//! scratch home, private bus) with three apps of the test's own. Typing,
//! Home and typing again puts the new letter at the start, and the
//! results follow; Shift selects and Delete removes the selection; Ctrl+
//! Right steps over a word. (The shell logs each drawing of the results:
//! "launcher results … rows=… caret=… chars=…".)
//!
//! Needs helix-comp built next to this test; skipped otherwise.

use std::time::{Duration, Instant};

use helix_test_support::headless::{sibling_binary, HeadlessSession, Options};

const SIZE: (u32, u32) = (1280, 720);

/// The latest drawing of the results: (rows, caret, chars).
fn latest(session: &HeadlessSession) -> Option<(usize, usize, usize)> {
    let log = session.log();
    let line = log.lines().rev().find(|l| l.contains("launcher results"))?;
    let field = |name: &str| line.split(&format!(" {name}=")).nth(1).and_then(|v| v.split_whitespace().next()).and_then(|v| v.parse().ok());
    Some((field("rows")?, field("caret")?, field("chars")?))
}

/// Wait until the latest drawing is `want`.
fn until(session: &HeadlessSession, what: &str, want: (usize, usize, usize)) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while latest(session) != Some(want) {
        assert!(Instant::now() < deadline, "{what}: {:?}, not {want:?}\n{}", latest(session), session.log());
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Wait until the latest drawing has `want` characters in the field.
fn chars(session: &HeadlessSession, what: &str, want: usize) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while latest(session).map(|l| l.2) != Some(want) {
        assert!(Instant::now() < deadline, "{what}: {:?}\n{}", latest(session), session.log());
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn search_field_edits_in_place() {
    let Some(comp) = sibling_binary("helix-comp") else {
        eprintln!("helix-comp is not built next to this test; skipped");
        return;
    };
    let shell = std::path::PathBuf::from(env!("CARGO_BIN_EXE_helix-shell"));
    // The test's apps, found before the system's.
    let data = std::env::temp_dir().join(format!("helix-launcher-text-{}", std::process::id()));
    let apps = data.join("applications");
    std::fs::create_dir_all(&apps).unwrap();
    for name in ["Zqxa", "Bqxa", "Cqxa"] {
        std::fs::write(apps.join(format!("org.example.{name}.desktop")), format!("[Desktop Entry]\nType=Application\nName=Wvk {name}\nExec=true\n")).unwrap();
    }
    let settings = "[org/gnome/desktop/interface]\nenable-hot-corners=false\nenable-animations=false\n";
    let env = vec![
        ("RUST_LOG".to_owned(), "info,helix_shell::ui=debug".to_owned()),
        ("XDG_DATA_DIRS".to_owned(), format!("{}:/usr/local/share:/usr/share", data.display())),
    ];
    let Some(mut session) = HeadlessSession::start(Options { comp: &comp, shell: Some(&shell), size: SIZE, settings, env }) else {
        let _ = std::fs::remove_dir_all(&data);
        return;
    };
    assert!(session.wait_for_log("namespace=\"helix-panel\"", Duration::from_secs(30)), "the shell's panel:\n{}", session.log());
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let conn = session.bus().connect().await;
        conn.call_method(Some("org.gnome.Shell"), "/org/gnome/Shell", Some("org.gnome.Shell"), "ShowApplications", &()).await.expect("ShowApplications");
    });
    assert!(session.wait_for_log("namespace=\"helix-launcher\"", Duration::from_secs(10)), "the launcher:\n{}", session.log());
    std::thread::sleep(Duration::from_millis(500));

    session.input("type qxa");
    until(&session, "\"qxa\": the three apps", (3, 3, 3));
    // Home (evdev 102), then a letter: it goes in at the start ("zqxa",
    // not "qxaz"), and the results narrow to the one app.
    session.input("tap 102");
    until(&session, "the caret at the start", (3, 0, 3));
    session.input("type z");
    until(&session, "\"zqxa\": one app", (1, 1, 4));
    // Shift+Left (42, 105) selects the "z"; Delete (111) removes it.
    session.input("tap 42 105");
    session.input("tap 111");
    until(&session, "\"qxa\" again", (3, 0, 3));
    // Ctrl+Right (29, 106): to the end of the word.
    session.input("tap 29 106");
    until(&session, "after the word", (3, 3, 3));
    drop(session);
    let _ = std::fs::remove_dir_all(&data);
}

/// A held key repeats (helixdesktop/desktop#361): typing in the overview
/// moves to the launcher's search, and holding Backspace there (evdev 14)
/// keeps erasing until the field is empty and the app grid is back, not
/// just one letter. The
/// compositor only sends the press; the shell repeats it at the rate the
/// keyboard settings give.
#[test]
fn held_backspace_keeps_erasing() {
    let Some(comp) = sibling_binary("helix-comp") else {
        eprintln!("helix-comp is not built next to this test; skipped");
        return;
    };
    let shell = std::path::PathBuf::from(env!("CARGO_BIN_EXE_helix-shell"));
    let data = std::env::temp_dir().join(format!("helix-launcher-repeat-{}", std::process::id()));
    let apps = data.join("applications");
    std::fs::create_dir_all(&apps).unwrap();
    std::fs::write(apps.join("org.example.Zqxa.desktop"), "[Desktop Entry]\nType=Application\nName=Wvk Zqxa\nExec=true\n").unwrap();
    let settings = "[org/gnome/desktop/interface]\nenable-hot-corners=false\nenable-animations=false\n\n[org/gnome/desktop/peripherals/keyboard]\nrepeat=true\ndelay=uint32 300\nrepeat-interval=uint32 30\n";
    let env = vec![
        ("RUST_LOG".to_owned(), "info,helix_shell::ui=debug".to_owned()),
        ("XDG_DATA_DIRS".to_owned(), format!("{}:/usr/local/share:/usr/share", data.display())),
    ];
    let Some(mut session) = HeadlessSession::start(Options { comp: &comp, shell: Some(&shell), size: SIZE, settings, env }) else {
        let _ = std::fs::remove_dir_all(&data);
        return;
    };
    assert!(session.wait_for_log("namespace=\"helix-panel\"", Duration::from_secs(30)), "the shell's panel:\n{}", session.log());
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let conn = session.bus().connect().await;
        let value = zbus::zvariant::Value::from(true);
        conn.call_method(Some("org.gnome.Shell"), "/org/gnome/Shell", Some("org.freedesktop.DBus.Properties"), "Set", &("org.gnome.Shell", "OverviewActive", value))
            .await
            .expect("OverviewActive");
    });
    assert!(session.wait_for_log("namespace=\"helix-overview\"", Duration::from_secs(10)), "the overview:\n{}", session.log());
    std::thread::sleep(Duration::from_millis(500));

    session.input("type qxaqxa");
    chars(&session, "six letters typed", 6);
    // Emptied, the launcher goes back to the app grid (which logs "app
    // grid shown", not the results).
    let grids = |session: &HeadlessSession| session.log().matches("app grid shown").count();
    let before = grids(&session);
    session.input("key 14 down");
    let deadline = Instant::now() + Duration::from_secs(10);
    while grids(&session) == before {
        assert!(Instant::now() < deadline, "the held Backspace did not empty the field: {:?}\n{}", latest(&session), session.log());
        std::thread::sleep(Duration::from_millis(20));
    }
    session.input("key 14 up");
    drop(session);
    let _ = std::fs::remove_dir_all(&data);
}
