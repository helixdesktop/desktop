//! The app grid's order end to end (helixdesktop/spec
//! `contracts/wayland/README.md`, "App grid", "Order"; desktop#321): in a
//! headless Helix session (helix-comp with helix-shell, scratch home,
//! private bus) with a layout GNOME Shell left behind in
//! `app-picker-layout` and no custom order in Helix, the grid is
//! alphabetical at once. Dragging an icon to a new place switches it to
//! the custom order (`app-grid-custom-order`, and the layout written), kept
//! when the launcher opens again; "Sort Alphabetically" in the grid
//! background's menu (right click, or the Menu key with nothing selected)
//! sorts it again and resets the layout.
//!
//! The apps are desktop files of the test's own, named to sort first; the
//! cells and menu entries are found from the shell's debug log ("app grid
//! shown", "menu shown"). Needs helix-comp built next to this test;
//! skipped otherwise.

use std::time::{Duration, Instant};

use helix_test_support::headless::{helix_schemas, sibling_binary, HeadlessSession, Options};

const ALPHA: &str = "org.example.OrderAlpha.desktop";
const MIKE: &str = "org.example.OrderMike.desktop";
const ZULU: &str = "org.example.OrderZulu.desktop";

type Cells = Vec<(String, [i32; 4])>;

fn call(session: &HeadlessSession, method: &str) {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let conn = session.bus().connect().await;
        conn.call_method(Some("org.gnome.Shell"), "/org/gnome/Shell", Some("org.gnome.Shell"), method, &()).await.expect(method);
    });
}

/// `label@x,y,w,h` words after `field=` in the `nth` (0-based) log line
/// with `what`, waiting for it.
fn shown(session: &HeadlessSession, what: &str, field: &str, nth: usize) -> Cells {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let log = session.log();
        if let Some(line) = log.lines().filter(|l| l.contains(what)).nth(nth) {
            return line
                .split_whitespace()
                .map(|w| w.trim_matches(|c| c == '"' || c == '\''))
                .map(|w| w.strip_prefix(field).unwrap_or(w).trim_matches('"'))
                .filter_map(|w| {
                    let (key, rect) = w.split_once('@')?;
                    let n: Vec<i32> = rect.split(',').map(|v| v.parse().ok()).collect::<Option<_>>()?;
                    (n.len() == 4).then(|| (key.to_owned(), [n[0], n[1], n[2], n[3]]))
                })
                .collect();
        }
        assert!(Instant::now() < deadline, "no {what} ({nth}):\n{log}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn count(session: &HeadlessSession, what: &str) -> usize {
    session.log().lines().filter(|l| l.contains(what)).count()
}

/// The next "app grid shown" after `n` of them.
fn grid(session: &HeadlessSession, n: usize) -> Cells {
    shown(session, "app grid shown", "cells=", n)
}

/// The test's apps in the order the page shows them.
fn ours(cells: &Cells) -> Vec<&str> {
    cells.iter().map(|(k, _)| k.as_str()).filter(|k| [ALPHA, MIKE, ZULU].contains(k)).collect()
}

fn rect(cells: &Cells, key: &str) -> [i32; 4] {
    cells.iter().find(|(k, _)| k == key).unwrap_or_else(|| panic!("no cell {key} in {cells:?}")).1
}

/// Open the launcher (closed first, by Escape): its first page.
fn open(session: &mut HeadlessSession) -> Cells {
    let n = count(session, "app grid shown");
    call(session, "ShowApplications");
    let cells = grid(session, n);
    std::thread::sleep(Duration::from_millis(300));
    cells
}

fn close(session: &mut HeadlessSession) {
    session.input("key 1 1\nkey 1 0");
    std::thread::sleep(Duration::from_millis(300));
}

fn keyfile(session: &HeadlessSession) -> String {
    std::fs::read_to_string(session.home().join(".config/glib-2.0/settings/keyfile")).unwrap_or_default()
}

/// Until the settings keyfile satisfies `ok`.
fn settings_until(session: &HeadlessSession, what: &str, ok: impl Fn(&str) -> bool) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let k = keyfile(session);
        if ok(&k) {
            return k;
        }
        assert!(Instant::now() < deadline, "{what}:\n{k}\n{}", session.log());
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// `id`'s position in the written `app-picker-layout` (its first page).
fn position(layout: &str, id: &str) -> Option<i32> {
    let rest = &layout[layout.find(&format!("'{id}': <{{'position': <"))? + id.len() + 19..];
    rest[..rest.find('>')?].parse().ok()
}

fn custom_order(keyfile: &str) -> bool {
    keyfile.lines().any(|l| l.trim() == "app-grid-custom-order=true")
}

#[test]
fn grid_is_alphabetical_until_rearranged() {
    let Some(comp) = sibling_binary("helix-comp") else {
        eprintln!("helix-comp is not built next to this test; skipped");
        return;
    };
    let Some(schemas) = helix_schemas() else { return };
    let shell = std::path::PathBuf::from(env!("CARGO_BIN_EXE_helix-shell"));
    let share = std::env::temp_dir().join(format!("helix-grid-order-{}", std::process::id()));
    let apps = share.join("applications");
    std::fs::create_dir_all(&apps).unwrap();
    // Named to sort before the installed apps.
    for (file, name) in [(ALPHA, "Aaa Order Alpha"), (MIKE, "aaa order Mike"), (ZULU, "Aaa Order Zulu")] {
        std::fs::write(apps.join(file), format!("[Desktop Entry]\nType=Application\nName={name}\nExec=true\nTerminal=false\n")).unwrap();
    }
    // GNOME Shell's old order: Zulu, a removed app, Mike, Alpha.
    let settings = format!(
        "[org/gnome/desktop/interface]\nenable-hot-corners=false\nenable-animations=false\n\n[org/gnome/shell]\nfavorite-apps=@as []\napp-picker-layout=[{{'{ZULU}': <{{'position': <0>}}>, 'gone.desktop': <{{'position': <1>}}>, '{MIKE}': <{{'position': <2>}}>, '{ALPHA}': <{{'position': <3>}}>}}]\n"
    );
    let env = vec![
        ("RUST_LOG".to_owned(), "info,helix_shell::ui::app_grid=debug,helix_shell::ui::window_menu=debug".to_owned()),
        ("XDG_DATA_DIRS".to_owned(), format!("{}:/usr/local/share:/usr/share", share.display())),
        ("GSETTINGS_SCHEMA_DIR".to_owned(), schemas.to_string_lossy().into_owned()),
    ];
    let Some(mut session) = HeadlessSession::start(Options { comp: &comp, shell: Some(&shell), size: (1280, 800), settings: &settings, env }) else { return };
    assert!(session.wait_for_log("namespace=\"helix-panel\"", Duration::from_secs(30)), "the shell's panel:\n{}", session.log());
    std::thread::sleep(Duration::from_millis(500));

    // Alphabetical at once, whatever GNOME left behind (case-insensitive).
    let cells = open(&mut session);
    assert_eq!(ours(&cells), [ALPHA, MIKE, ZULU], "{cells:?}");
    assert_eq!(cells.first().map(|(k, _)| k.as_str()), Some(ALPHA), "sorting first: {cells:?}");
    assert!(!custom_order(&keyfile(&session)));

    // The background's menu: "Sort Alphabetically", dimmed (already so).
    let menus = count(&session, "menu shown");
    session.input("click 1272 400 273");
    let entries = shown(&session, "menu shown", "entries=", menus);
    assert_eq!(entries.iter().map(|(l, _)| l.as_str()).collect::<Vec<_>>(), ["Sort_Alphabetically"], "{}", session.log());
    session.input("key 1 1\nkey 1 0");
    std::thread::sleep(Duration::from_millis(300));

    // Zulu dragged before Alpha (onto the left of Alpha's cell, beside
    // its icon): the custom order, the layout written.
    let n = count(&session, "app grid shown");
    let [zx, zy, zw, zh] = rect(&cells, ZULU);
    let [ax, ay, _, ah] = rect(&cells, ALPHA);
    let (from, to) = ((zx + zw / 2, zy + zh / 2), (ax + 4, ay + ah / 2));
    session.input(&format!("move {} {}\nbutton 272 1", from.0, from.1));
    for i in 1..=10 {
        let (x, y) = (from.0 + (to.0 - from.0) * i / 10, from.1 + (to.1 - from.1) * i / 10);
        session.input(&format!("move {x} {y}"));
        std::thread::sleep(Duration::from_millis(30));
    }
    session.input("button 272 0");
    assert!(session.wait_for_log("app grid in a custom order", Duration::from_secs(10)), "{}", session.log());
    let k = settings_until(&session, "the custom order kept", custom_order);
    let after = grid(&session, n);
    assert_eq!(ours(&after), [ZULU, ALPHA, MIKE], "{after:?}");
    let has_gnome_shell = helix_settings::has_schema("org.gnome.shell");
    if has_gnome_shell {
        let line = k.lines().find(|l| l.starts_with("app-picker-layout=")).unwrap_or_default();
        let (z, a) = (position(line, ZULU), position(line, ALPHA));
        assert!(z.is_some() && a.is_some() && z < a && !line.contains("gone.desktop"), "the layout as shown: {line}");
    }

    // Opened again: still the custom order.
    close(&mut session);
    let cells = open(&mut session);
    assert_eq!(ours(&cells), [ZULU, ALPHA, MIKE], "{cells:?}");

    // Menu key with nothing selected: the background's menu, its entry
    // selected; Return sorts alphabetically again.
    let n = count(&session, "app grid shown");
    let menus = count(&session, "menu shown");
    session.input("keysym 0xff67 1\nkeysym 0xff67 0");
    let entries = shown(&session, "menu shown", "entries=", menus);
    assert!(entries.iter().any(|(l, _)| l == "Sort_Alphabetically"), "{entries:?}");
    session.input("keysym 0xff0d 1\nkeysym 0xff0d 0");
    assert!(session.wait_for_log("app grid sorted alphabetically", Duration::from_secs(10)), "{}", session.log());
    let k = settings_until(&session, "the custom order off", |k| !custom_order(k));
    if has_gnome_shell {
        assert!(!k.contains("app-picker-layout="), "app-picker-layout reset:\n{k}");
    }
    let after = grid(&session, n);
    assert_eq!(ours(&after), [ALPHA, MIKE, ZULU], "{after:?}");
    close(&mut session);
    let cells = open(&mut session);
    assert_eq!(ours(&cells), [ALPHA, MIKE, ZULU], "{cells:?}");
    drop(session);
    let _ = std::fs::remove_dir_all(&share);
    let _ = std::fs::remove_dir_all(&schemas);
}
