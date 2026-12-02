//! A dock shown from the screen edge (helixdesktop/desktop#319;
//! helixdesktop/spec `contracts/wayland/README.md`, "Dock", "Showing and
//! hiding"), in a headless Helix session (helix-comp with helix-shell,
//! scratch home, private bus): with `autohide`, a pointer resting on the
//! edge away from the dock shows it, and it stays shown while the pointer
//! stays there (it no longer hides and shows again over and over); it
//! hides `hide-delay` seconds after the pointer leaves both the edge and
//! the dock, unless the pointer comes back to either first; and the edge
//! strip, which stays while the dock is shown, never takes a click meant
//! for the dock.
//!
//! Needs helix-comp built next to this test; skipped otherwise.

use std::path::Path;
use std::time::{Duration, Instant};

use helix_test_support::headless::{sibling_binary, HeadlessSession, Options};

const APP: &str = "org.example.DockEdge";
/// Away from the dock, on the bottom edge (the session is 1280×800).
const EDGE: (i32, i32) = (100, 799);
/// Well above the edge, not on the dock.
const AWAY: (i32, i32) = (100, 400);

/// A harmless app (it touches a file in the scratch home).
fn app(home: &Path) {
    let dir = home.join(".local/share/applications");
    std::fs::create_dir_all(&dir).unwrap();
    let entry = "[Desktop Entry]\nType=Application\nName=Dock Edge\nExec=sh -c 'touch \"$HOME/launched\"'\nIcon=application-x-executable\n";
    std::fs::write(dir.join(format!("{APP}.desktop")), entry).unwrap();
}

/// A session whose dock hides by itself (`autohide`, no `intellihide`),
/// shows on resting at the edge (no pressure needed) after a quarter of a
/// second, and hides `hide-delay` (one second) after the pointer leaves;
/// once the dock has hidden.
fn start() -> Option<HeadlessSession> {
    let Some(comp) = sibling_binary("helix-comp") else {
        eprintln!("helix-comp is not built next to this test; skipped");
        return None;
    };
    let shell = std::path::PathBuf::from(env!("CARGO_BIN_EXE_helix-shell"));
    let settings = format!(
        "[org/gnome/desktop/interface]\nenable-hot-corners=false\nenable-animations=false\n\n[org/gnome/shell]\nfavorite-apps=['{APP}.desktop']\n\n[org/gnome/shell/extensions/dash-to-dock]\ndock-fixed=false\nautohide=true\nintellihide=false\nrequire-pressure-to-show=false\nshow-delay=0.25\nhide-delay=1.0\nshow-trash=false\nshow-mounts=false\nshow-show-apps-button=false\n"
    );
    let env = vec![("RUST_LOG".to_owned(), "info,helix_shell::ui::dock=debug".to_owned())];
    let session = HeadlessSession::start_prepared(Options { comp: &comp, shell: Some(&shell), size: (1280, 800), settings: &settings, env }, app)?;
    assert!(session.wait_for_log("namespace=\"helix-panel\"", Duration::from_secs(30)), "the shell's panel:\n{}", session.log());
    wait_shown(&session, false, Duration::from_secs(10), "the dock hides by itself (autohide)");
    Some(session)
}

/// Whether the dock is shown, by each "dock" line of the log after its
/// first `from` lines.
fn shown_since(log: &str, from: usize) -> Vec<bool> {
    log.lines().skip(from).filter(|l| l.contains(" dock") && l.contains("shown=")).map(|l| l.contains("shown=true")).collect()
}

fn lines(session: &HeadlessSession) -> usize {
    session.log().lines().count()
}

/// Until the dock's last state is `shown`; how long that took.
fn wait_shown(session: &HeadlessSession, shown: bool, within: Duration, what: &str) -> Duration {
    let start = Instant::now();
    loop {
        if shown_since(&session.log(), 0).last() == Some(&shown) {
            return start.elapsed();
        }
        assert!(start.elapsed() < within, "{what}: the dock is not {}:\n{}", if shown { "shown" } else { "hidden" }, session.log());
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// The dock never hid in the log's lines after the first `from`.
fn never_hid(session: &HeadlessSession, from: usize, what: &str) {
    let states = shown_since(&session.log(), from);
    assert!(states.iter().all(|s| *s), "{what}: the dock hid ({states:?}):\n{}", session.log());
}

fn move_to(session: &mut HeadlessSession, (x, y): (i32, i32)) {
    session.input(&format!("move {x} {y}"));
}

/// Rest on the edge away from the dock: it shows.
fn reveal(session: &mut HeadlessSession) {
    move_to(session, EDGE);
    wait_shown(session, true, Duration::from_secs(5), "resting on the edge shows the dock");
}

/// The last "dock" line's bar (layout coordinates).
fn dock_bar(session: &HeadlessSession) -> (i32, i32, i32, i32) {
    let log = session.log();
    let line = log.lines().rev().find(|l| l.contains(" dock") && l.contains("rect=(")).expect("a dock line");
    let rect = line.split("rect=(").nth(1).and_then(|r| r.split(')').next()).expect("its rect");
    let n: Vec<i32> = rect.split(',').map(|v| v.trim().parse().unwrap()).collect();
    (n[0], n[1], n[2], n[3])
}

/// The pointer rests on the edge, away from the dock, without moving: the
/// dock shows, and stays shown for several of the former 1.5 s grace
/// periods; it never hides and shows again.
#[test]
fn a_pointer_resting_on_the_edge_keeps_the_dock_shown() {
    let Some(mut session) = start() else { return };
    let before = lines(&session);
    reveal(&mut session);
    let shown = lines(&session);
    std::thread::sleep(Duration::from_secs(5));
    never_hid(&session, shown, "resting on the edge");
    let states = shown_since(&session.log(), before);
    assert!(states.iter().skip_while(|s| !**s).all(|s| *s), "shown once, for good: {states:?}");
}

/// Moving up off the edge, not onto the dock, hides the dock after
/// `hide-delay`, not before.
#[test]
fn moving_away_from_the_edge_hides_the_dock_after_the_delay() {
    let Some(mut session) = start() else { return };
    reveal(&mut session);
    std::thread::sleep(Duration::from_millis(500));
    let shown = lines(&session);
    move_to(&mut session, AWAY);
    let took = wait_shown(&session, false, Duration::from_secs(5), "moved away from the edge");
    assert!(took >= Duration::from_millis(800), "hid before hide-delay (1 s): {took:?}");
    assert!(took < Duration::from_millis(2500), "hid long after hide-delay (1 s): {took:?}");
    // It hid once, without showing again (the pointer is away).
    std::thread::sleep(Duration::from_millis(1000));
    let states = shown_since(&session.log(), shown);
    assert_eq!(states.last(), Some(&false), "still hidden: {states:?}");
    assert!(states.iter().skip_while(|s| **s).all(|s| !*s), "hidden for good: {states:?}");
}

/// Coming back to the edge, or onto the dock, before `hide-delay` runs
/// out keeps the dock shown; going from the dock to the edge and back
/// does too; a click on the dock's last row (over the edge strip) reaches
/// the dock; leaving both at last hides it.
#[test]
fn coming_back_before_the_delay_keeps_the_dock_shown() {
    let Some(mut session) = start() else { return };
    reveal(&mut session);
    let shown = lines(&session);
    let (bx, _, bw, _) = dock_bar(&session);
    let on_dock_edge = (bx + bw / 2, 799);

    // Away, then back to the edge before hide-delay.
    move_to(&mut session, AWAY);
    std::thread::sleep(Duration::from_millis(400));
    move_to(&mut session, EDGE);
    std::thread::sleep(Duration::from_millis(2000));
    never_hid(&session, shown, "back to the edge");

    // Away, then onto the dock (its middle, on the screen's last row,
    // where the edge strip is too).
    move_to(&mut session, AWAY);
    std::thread::sleep(Duration::from_millis(400));
    move_to(&mut session, on_dock_edge);
    std::thread::sleep(Duration::from_millis(2000));
    never_hid(&session, shown, "onto the dock");

    // Along the edge from the dock to the strip and back.
    move_to(&mut session, EDGE);
    std::thread::sleep(Duration::from_millis(300));
    move_to(&mut session, on_dock_edge);
    std::thread::sleep(Duration::from_millis(1500));
    never_hid(&session, shown, "along the edge");

    // The strip under the dock's last row does not take the click.
    session.input(&format!("click {} {}", on_dock_edge.0, on_dock_edge.1));
    assert!(session.wait_for_log(&format!("launching from the dock app=\"{APP}.desktop\""), Duration::from_secs(5)), "the click on the dock's last row reached the dock:\n{}", session.log());
    let launched = session.home().join("launched");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !launched.exists() {
        assert!(Instant::now() < deadline, "the app did not run");
        std::thread::sleep(Duration::from_millis(100));
    }
    never_hid(&session, shown, "clicked");

    // Leaving both: it hides.
    move_to(&mut session, AWAY);
    let took = wait_shown(&session, false, Duration::from_secs(5), "left the edge and the dock");
    assert!(took >= Duration::from_millis(800), "hid before hide-delay (1 s): {took:?}");
}
