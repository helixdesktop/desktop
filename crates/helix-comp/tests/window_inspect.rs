//! `helixctl`'s window inspection (helixdesktop/desktop#314, helixdesktop/spec
//! `contracts/dbus/org.helixdesktop.Windows.md`): what the compositor tells
//! about a Wayland window and an X11 one, who may ask, and the pick.
//!
//! Runs the real `helix-comp` headless; needs `dbus-daemon` (and for the
//! X11 test Xwayland), skipped otherwise. The pick needs `helix-shell`,
//! and the gate test `bwrap`; each is skipped without them. `helixctl`
//! itself is run where it was built.

mod common;

use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use common::xwm::{self, X};
use helix_test_support::headless::{sibling_binary, HeadlessSession, Options};
use serde_json::Value as Json;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt};

const BUS: &str = "org.helixdesktop.Windows";
const PATH: &str = "/org/helixdesktop/Windows";

/// Call `method` of `org.helixdesktop.Windows` on the bus at `address`.
fn call_on(address: &str, method: &str, id: Option<u32>) -> Result<String, String> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let conn = zbus::connection::Builder::address(address).unwrap().build().await.map_err(|e| e.to_string())?;
        let reply = match id {
            Some(id) => conn.call_method(Some(BUS), PATH, Some(BUS), method, &(id,)).await,
            None => conn.call_method(Some(BUS), PATH, Some(BUS), method, &()).await,
        };
        match reply {
            Ok(reply) => {
                if method == "PickWindow" {
                    Ok(reply.body().deserialize::<u32>().unwrap().to_string())
                } else {
                    Ok(reply.body().deserialize::<String>().unwrap())
                }
            }
            Err(zbus::Error::MethodError(name, message, _)) => Err(format!("{name}: {}", message.unwrap_or_default())),
            Err(err) => Err(err.to_string()),
        }
    })
}

fn json(session: &HeadlessSession, method: &str, id: Option<u32>) -> Json {
    let text = call_on(session.bus().address(), method, id).unwrap_or_else(|e| panic!("{method}: {e}"));
    serde_json::from_str(&text).unwrap()
}

/// The windows, waiting until `found` picks one.
fn window_where(session: &HeadlessSession, what: &str, found: impl Fn(&Json) -> bool) -> Json {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let windows = json(session, "ListWindows", None);
        if let Some(w) = windows.as_array().unwrap().iter().find(|w| found(w)) {
            return w.clone();
        }
        assert!(Instant::now() < deadline, "{what}: {windows:#}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// `helixctl` with `args` against the session's bus, when it was built.
fn helixctl(session: &HeadlessSession, args: &[&str]) -> Option<std::process::Output> {
    let program = sibling_binary("helixctl")?;
    Some(Command::new(program).args(args).env("DBUS_SESSION_BUS_ADDRESS", session.bus().address()).output().unwrap())
}

fn comp() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_helix-comp"))
}

#[test]
fn a_wayland_window() {
    let Some(session) = HeadlessSession::start(Options { comp: &comp(), shell: None, size: (1280, 800), settings: "", env: vec![("RUST_LOG".into(), "info,helix_comp::windows=debug".into())] }) else { return };
    let mut c = common::connect(&session);
    // A main window of a fixed size, drawing its own frame, and a dialog
    // of it.
    let (main, ()) = c.toplevel((400, 300), |_, t| {
        t.toplevel.set_app_id("org.example.Inspected".into());
        t.toplevel.set_title("Inspected main".into());
        t.toplevel.set_min_size(400, 300);
        t.toplevel.set_max_size(400, 300);
    });
    let (_dialog, ()) = c.toplevel((200, 100), |_, t| {
        t.toplevel.set_app_id("org.example.Inspected".into());
        t.toplevel.set_title("Inspected dialog".into());
        t.toplevel.set_parent(Some(&main.toplevel));
    });
    let main = window_where(&session, "no main window", |w| w["title"] == "Inspected main");
    let dialog = window_where(&session, "no dialog", |w| w["title"] == "Inspected dialog");
    let main_id = main["id"].as_u64().unwrap();
    assert_eq!(main["kind"], "wayland");
    assert_eq!(main["app_id"], "org.example.Inspected");
    assert_eq!(main["listed"], true);
    assert_eq!(main["pid"], std::process::id());
    assert_eq!(main["sandboxed"], false);
    assert_eq!(main["frame"]["drawn_by"], "client", "{main:#}");
    assert_eq!(main["wayland"]["min_size"], serde_json::json!([400, 300]));
    assert_eq!(main["wayland"]["max_size"], serde_json::json!([400, 300]));
    assert_eq!(main["wayland"]["decoration"]["mode"], "client_side");
    assert_eq!(main["geometry"]["width"], 400);
    assert_eq!(main["actions"]["resize"]["allowed"], false, "{:#}", main["actions"]);
    assert!(main["actions"]["resize"]["why_not"].as_str().unwrap().contains("size"), "{:#}", main["actions"]);
    assert_eq!(main["surface"]["buffer_size"], serde_json::json!([400, 300]));
    assert_eq!(dialog["parent"], main_id);
    assert_eq!(dialog["wayland"]["parent"], main_id);
    assert_eq!(dialog["focused"], true, "the newest window has the focus: {dialog:#}");
    let active = json(&session, "GetActiveWindow", None);
    assert_eq!(active["id"], dialog["id"]);
    // One window by id, and an id that is no window.
    assert_eq!(json(&session, "GetWindow", Some(main_id as u32))["title"], "Inspected main");
    let missing = call_on(session.bus().address(), "GetWindow", Some(999_999)).unwrap_err();
    assert!(missing.contains("no window"), "{missing}");
    // The monitors, the workspaces and the compositor.
    let outputs = json(&session, "ListOutputs", None);
    assert_eq!(outputs[0]["geometry"]["width"], 1280);
    assert!(json(&session, "ListWorkspaces", None)["count"].as_u64().unwrap() >= 1);
    let info = json(&session, "GetCompositor", None);
    assert_eq!(info["backend"], "headless");
    // Mapped windows are logged at debug.
    assert!(session.wait_for_log("window mapped", Duration::from_secs(5)), "no map-time log:\n{}", session.log());
    assert!(session.log().contains("Inspected main"));

    // helixctl's table and one window's properties.
    if let Some(out) = helixctl(&session, &["windows"]) {
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert!(text.contains("Inspected main") && text.contains("wayland"), "{text}");
        let out = helixctl(&session, &["--json", "window", &main_id.to_string()]).unwrap();
        let parsed: Json = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(parsed["id"], main_id);
        let out = helixctl(&session, &["window", "999999"]).unwrap();
        assert_eq!(out.status.code(), Some(1));
    }
}

/// The next `WindowChanged` on `signals` (its id and destination), or
/// none within `wait`.
async fn next_change(signals: &mut zbus::MessageStream, wait: Duration) -> Option<(u32, Option<String>)> {
    use futures_util::StreamExt;
    let message = tokio::time::timeout(wait, signals.next()).await.ok()??.ok()?;
    let destination = message.header().destination().map(|d| d.to_string());
    Some((message.body().deserialize::<u32>().ok()?, destination))
}

#[test]
fn watching_a_window() {
    let Some(session) = HeadlessSession::start(Options { comp: &comp(), shell: None, size: (1280, 800), settings: "", env: Vec::new() }) else { return };
    let mut c = common::connect(&session);
    let (t, ()) = c.toplevel((300, 200), |_, t| t.toplevel.set_title("Watched".into()));
    let id = window_where(&session, "no watched window", |w| w["title"] == "Watched")["id"].as_u64().unwrap() as u32;
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    // The connections below are dropped in the runtime (also on a failure).
    let _in_runtime = rt.enter();
    let address = session.bus().address().to_owned();
    let rule = zbus::MatchRule::builder().msg_type(zbus::message::Type::Signal).interface(BUS).unwrap().member("WindowChanged").unwrap().build();
    let (watcher, mut signals, _bystander, mut overheard) = rt.block_on(async {
        let watcher = zbus::connection::Builder::address(address.as_str()).unwrap().build().await.unwrap();
        let signals = zbus::MessageStream::for_match_rule(rule.clone(), &watcher, None).await.unwrap();
        let version: u32 = zbus::Proxy::new(&watcher, BUS, PATH, BUS).await.unwrap().get_property("Version").await.unwrap();
        assert!(version >= 2, "Watch is in version 2");
        watcher.call_method(Some(BUS), PATH, Some(BUS), "Watch", &(id,)).await.unwrap();
        // Another caller with the same match rule but no Watch.
        let bystander = zbus::connection::Builder::address(address.as_str()).unwrap().build().await.unwrap();
        let overheard = zbus::MessageStream::for_match_rule(rule.clone(), &bystander, None).await.unwrap();
        (watcher, signals, bystander, overheard)
    });
    let me = watcher.unique_name().unwrap().to_string();

    // Nothing changed: nothing is said (commits alone are not changes).
    // (Once the window has settled: its first configures acked.)
    loop {
        c.roundtrip();
        if rt.block_on(next_change(&mut signals, Duration::from_millis(400))).is_none() {
            break;
        }
    }
    t.surface.commit();
    c.roundtrip();
    assert_eq!(rt.block_on(next_change(&mut signals, Duration::from_millis(400))), None);
    // A new title: said, to the watcher alone.
    t.toplevel.set_title("Watched, renamed".into());
    t.surface.commit();
    c.roundtrip();
    assert_eq!(rt.block_on(next_change(&mut signals, Duration::from_secs(5))), Some((id, Some(me.clone()))));
    assert_eq!(json(&session, "GetWindow", Some(id))["title"], "Watched, renamed");
    assert_eq!(rt.block_on(next_change(&mut overheard, Duration::from_millis(300))), None, "a caller that did not Watch heard it");

    // helixctl --watch hears of it too (a line per change, then the window
    // going away).
    let watching = sibling_binary("helixctl").map(|program| {
        let mut child = Command::new(program)
            .args(["window", &id.to_string(), "--watch"])
            .env("DBUS_SESSION_BUS_ADDRESS", session.bus().address())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let (lines_tx, lines) = std::sync::mpsc::channel();
        let stdout = child.stdout.take().unwrap();
        std::thread::spawn(move || {
            use std::io::BufRead;
            for line in std::io::BufReader::new(stdout).lines().map_while(Result::ok) {
                let _ = lines_tx.send(line);
            }
        });
        // Until it watches.
        let mut text = String::new();
        while !text.contains("Watching window") {
            let line = lines.recv_timeout(Duration::from_secs(10)).unwrap_or_else(|_| panic!("helixctl never watched: {text}"));
            text.push_str(&line);
            text.push('\n');
        }
        (child, lines, text)
    });
    t.toplevel.set_title("Watched, again".into());
    t.surface.commit();
    c.roundtrip();
    assert_eq!(rt.block_on(next_change(&mut signals, Duration::from_secs(5))), Some((id, Some(me.clone()))));
    let mut watching = watching;
    if let Some((_, lines, text)) = watching.as_mut() {
        // helixctl printed the change (before the window goes).
        while !text.contains("Watched, again") {
            let line = lines.recv_timeout(Duration::from_secs(10)).unwrap_or_else(|_| panic!("helixctl did not show the change: {text}"));
            text.push_str(&line);
            text.push('\n');
        }
    }

    // Gone: said once more.
    t.toplevel.destroy();
    t.xdg.destroy();
    t.surface.destroy();
    c.roundtrip();
    assert_eq!(rt.block_on(next_change(&mut signals, Duration::from_secs(5))), Some((id, Some(me))));
    if let Some((child, lines, mut text)) = watching {
        let out = child.wait_with_output().unwrap();
        text.extend(lines.iter().map(|l| l + "\n"));
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        assert!(text.contains("title: \"Watched, renamed\" → \"Watched, again\""), "{text}");
        assert!(text.contains(&format!("window {id} is gone")), "{text}");
    }

    // After Unwatch, nothing more.
    let (t2, ()) = c.toplevel((300, 200), |_, t| t.toplevel.set_title("Second".into()));
    let second = window_where(&session, "no second window", |w| w["title"] == "Second")["id"].as_u64().unwrap() as u32;
    rt.block_on(async {
        watcher.call_method(Some(BUS), PATH, Some(BUS), "Watch", &(0u32,)).await.unwrap();
    });
    loop {
        c.roundtrip();
        if rt.block_on(next_change(&mut signals, Duration::from_millis(400))).is_none() {
            break;
        }
    }
    t2.toplevel.set_title("Second, renamed".into());
    t2.surface.commit();
    c.roundtrip();
    assert_eq!(rt.block_on(next_change(&mut signals, Duration::from_secs(5))).map(|(id, _)| id), Some(second), "watching every window");
    rt.block_on(async {
        watcher.call_method(Some(BUS), PATH, Some(BUS), "Unwatch", &()).await.unwrap();
    });
    t2.toplevel.set_title("Second, unwatched".into());
    t2.surface.commit();
    c.roundtrip();
    assert_eq!(rt.block_on(next_change(&mut signals, Duration::from_millis(400))), None);
}

/// Run by [`sandboxed_watchers`] inside the sandbox: try to `Watch`.
#[test]
fn sandboxed_watch_helper() {
    let Ok(address) = std::env::var("HELIX_INSPECT_BUS") else { return };
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let answer = rt.block_on(async {
        let conn = zbus::connection::Builder::address(address.as_str()).unwrap().build().await.unwrap();
        conn.call_method(Some(BUS), PATH, Some(BUS), "Watch", &(0u32,)).await
    });
    match answer {
        Ok(_) => println!("ANSWER allowed"),
        Err(zbus::Error::MethodError(name, _, _)) => println!("ANSWER refused {name}"),
        Err(err) => println!("ANSWER refused {err}"),
    }
}

/// Each Wayland window's latest requests and what Helix did with them
/// (`wayland.requests`, helixdesktop/desktop#334), oldest first.
#[test]
fn a_wayland_windows_requests() {
    use wayland_protocols::xdg::shell::client::xdg_toplevel::ResizeEdge;
    let Some(session) = HeadlessSession::start(Options { comp: &comp(), shell: None, size: (1280, 800), settings: "", env: Vec::new() }) else { return };
    let mut c = common::connect(&session);
    let (main, ()) = c.toplevel((400, 300), |_, t| {
        t.toplevel.set_title("Logged main".into());
        t.toplevel.set_min_size(200, 150);
    });
    // A modal dialog of it, as GTK 3 makes one.
    let (_dialog, _gtk) = c.toplevel((200, 100), |c, t| {
        t.toplevel.set_title("Logged dialog".into());
        let gtk = c.gtk_shell.get_gtk_surface(&t.surface, &c.qh, ());
        gtk.set_modal();
        t.toplevel.set_parent(Some(&main.toplevel));
        gtk
    });
    main.toplevel.set_maximized();
    c.roundtrip();
    main.toplevel.unset_maximized();
    c.roundtrip();
    // Not full screen, and no press held: ignored.
    main.toplevel.unset_fullscreen();
    main.toplevel._move(&c.seat, 12345);
    main.toplevel.resize(&c.seat, 12346, ResizeEdge::BottomRight);
    main.toplevel.set_min_size(250, 180);
    c.redraw(&main, (400, 300));
    // An activation without a token, while its app has the focus.
    let gtk_main = c.gtk_shell.get_gtk_surface(&main.surface, &c.qh, ());
    gtk_main.present(0);
    c.roundtrip();

    let m = window_where(&session, "no main window", |w| w["title"] == "Logged main" && w["wayland"]["requests"].as_array().is_some_and(|r| r.len() >= 8));
    let main_id = m["id"].clone();
    let requests = m["wayland"]["requests"].as_array().unwrap();
    let names: Vec<&str> = requests.iter().map(|r| r["request"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        [
            "xdg_toplevel.set_min_size",
            "xdg_toplevel.set_maximized",
            "xdg_toplevel.unset_maximized",
            "xdg_toplevel.unset_fullscreen",
            "xdg_toplevel.move",
            "xdg_toplevel.resize",
            "xdg_toplevel.set_min_size",
            "gtk_surface1.present",
        ],
        "{requests:#?}"
    );
    let results: Vec<&str> = requests.iter().map(|r| r["result"].as_str().unwrap()).collect();
    assert_eq!(results, ["applied", "granted", "granted", "ignored", "ignored", "ignored", "applied", "granted"], "{requests:#?}");
    assert_eq!(requests[0]["args"], serde_json::json!({ "width": 200, "height": 150 }));
    assert_eq!(requests[3]["why"], "not maximized, tiled or full screen");
    assert_eq!(requests[4]["args"], serde_json::json!({ "serial": 12345 }));
    assert!(requests[4]["why"].as_str().unwrap().contains("serial"), "{requests:#?}");
    assert_eq!(requests[5]["args"], serde_json::json!({ "serial": 12346, "edges": "bottom_right" }));
    assert_eq!(requests[6]["args"], serde_json::json!({ "width": 250, "height": 180 }));
    assert!(requests[7]["why"].as_str().unwrap().contains("own window"), "{requests:#?}");
    let seqs: Vec<u64> = requests.iter().map(|r| r["seq"].as_u64().unwrap()).collect();
    assert!(seqs.windows(2).all(|p| p[1] == p[0] + 1), "{seqs:?}");
    assert!(requests.iter().all(|r| r["ms_ago"].is_u64()));

    let d = window_where(&session, "no dialog", |w| w["title"] == "Logged dialog");
    let requests = d["wayland"]["requests"].as_array().unwrap();
    let names: Vec<&str> = requests.iter().map(|r| r["request"].as_str().unwrap()).collect();
    assert_eq!(names, ["gtk_surface1.set_modal", "xdg_toplevel.set_parent"], "{requests:#?}");
    assert_eq!(requests[1]["args"]["parent"], main_id);
    assert_eq!(requests[1]["result"], "applied");

    if let Some(out) = helixctl(&session, &["window", &main_id.to_string()]) {
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("wayland.requests (oldest first):\n"), "{text}");
        assert!(text.contains("xdg_toplevel.set_maximized() → granted\n"), "{text}");
        assert!(text.contains("xdg_toplevel.unset_fullscreen() → ignored (not maximized, tiled or full screen)\n"), "{text}");
        assert!(!text.contains("wayland.requests.0"), "{text}");
    }
}

#[test]
fn x11_windows() {
    let Some(session) = xwm::session() else { return };
    let x = X::new(&session);
    let string = u32::from(AtomEnum::STRING);
    let cardinal = u32::from(AtomEnum::CARDINAL);
    // A main window that asks for no decorations (_MOTIF_WM_HINTS).
    let main = x.window();
    x.set8(main, "WM_CLASS", string, b"inspected\0Inspected\0");
    x.set8(main, "WM_NAME", string, b"X main");
    x.set32(main, "_NET_WM_PID", cardinal, &[4242]);
    x.set8(main, "_NET_STARTUP_ID", x.atom("UTF8_STRING"), b"helixctl-test_TIME1234");
    // Decorations off, input mode and status set: both window managers
    // show all five words, as written (#335).
    x.set32(main, "_MOTIF_WM_HINTS", x.atom("_MOTIF_WM_HINTS"), &[2 | 4 | 8, 0, 0, 1, 1]);
    x.set_atoms(main, "WM_PROTOCOLS", &["WM_DELETE_WINDOW", "WM_TAKE_FOCUS", "_NET_WM_PING"]);
    // Set before mapping: kept (Smithay's window manager keeps the one
    // neither knows as well; Helix's own keeps only states it acts on).
    x.set_atoms(main, "_NET_WM_STATE", &["_NET_WM_STATE_SKIP_PAGER", "HELIX_TEST_STATE"]);
    // WM_NORMAL_HINTS: PMinSize | PMaxSize, 200×100 both.
    let mut hints = vec![0u32; 18];
    hints[0] = 16 | 32;
    hints[5] = 200;
    hints[6] = 100;
    hints[7] = 200;
    hints[8] = 100;
    x.set32(main, "WM_NORMAL_HINTS", AtomEnum::WM_SIZE_HINTS, &hints);
    x.conn.map_window(main).unwrap();
    x.flush();
    // A dialog of it.
    let dialog = x.window();
    x.set8(dialog, "WM_CLASS", string, b"inspected\0Inspected\0");
    x.set8(dialog, "WM_NAME", string, b"X dialog");
    // The whole list, in order, a type no window manager knows first.
    x.set_atoms(dialog, "_NET_WM_WINDOW_TYPE", &["_KDE_NET_WM_WINDOW_TYPE_OVERRIDE", "_NET_WM_WINDOW_TYPE_DIALOG", "_NET_WM_WINDOW_TYPE_NORMAL"]);
    x.set32(dialog, "WM_TRANSIENT_FOR", AtomEnum::WINDOW, &[main]);
    x.conn.map_window(dialog).unwrap();
    x.flush();

    let info = json(&session, "GetCompositor", None);
    let wm = if std::env::var("HELIX_XWM").as_deref() == Ok("smithay") { "smithay" } else { "helix" };
    assert_eq!(info["x11_window_manager"], wm, "{info:#}");
    assert!(info["xwayland_display"].as_str().is_some_and(|d| d.starts_with(':')));

    let m = window_where(&session, "no X main window", |w| w["title"] == "X main" && w["x11"]["mapped"] == true);
    let d = window_where(&session, "no X dialog", |w| w["title"] == "X dialog" && w["x11"]["mapped"] == true);
    let main_id = m["id"].as_u64().unwrap();
    assert_eq!(m["kind"], "x11");
    assert_eq!(m["x11"]["window_manager"], wm);
    assert_eq!(m["x11"]["window"], format!("{main:#x}"));
    assert_eq!(m["x11"]["override_redirect"], false);
    assert_eq!(m["x11"]["managed"], true);
    assert_eq!(m["x11"]["wm_class"], serde_json::json!(["inspected", "Inspected"]));
    assert_eq!(m["x11"]["net_wm_pid"], 4242);
    assert_eq!(m["x11"]["net_startup_id"], "helixctl-test_TIME1234");
    let motif = serde_json::json!({ "flags": 14, "functions": null, "decorations": 0, "input_mode": 1, "status": 1 });
    assert_eq!(m["x11"]["motif_wm_hints"], motif, "{:#}", m["x11"]);
    assert_eq!(m["x11"]["wm_normal_hints"]["min_size"], serde_json::json!([200, 100]), "{:#}", m["x11"]);
    assert_eq!(m["x11"]["wm_normal_hints"]["max_size"], serde_json::json!([200, 100]));
    assert_eq!(m["x11"]["wm_protocols"], serde_json::json!(["WM_DELETE_WINDOW", "WM_TAKE_FOCUS", "_NET_WM_PING"]), "{:#}", m["x11"]);
    let states = m["x11"]["net_wm_state"].as_array().unwrap();
    assert!(states.contains(&Json::from("_NET_WM_STATE_SKIP_PAGER")), "{:#}", m["x11"]);
    if wm == "smithay" {
        // Atoms neither window manager knows are shown by number.
        let unknown = format!("atom {}", x.atom("HELIX_TEST_STATE"));
        assert!(states.contains(&Json::from(unknown.as_str())), "{:#}", m["x11"]);
    }
    assert_eq!(m["frame"]["drawn_by"], "client", "no decorations asked for: {:#}", m["frame"]);
    assert!(m["frame"]["why"].as_str().unwrap().contains("_MOTIF_WM_HINTS"));
    assert_eq!(m["actions"]["resize"]["allowed"], false, "{:#}", m["actions"]);

    let override_type = format!("atom {}", x.atom("_KDE_NET_WM_WINDOW_TYPE_OVERRIDE"));
    assert_eq!(d["x11"]["net_wm_window_type"], serde_json::json!([override_type, "_NET_WM_WINDOW_TYPE_DIALOG", "_NET_WM_WINDOW_TYPE_NORMAL"]), "{:#}", d["x11"]);
    assert_eq!(d["x11"]["wm_transient_for"], format!("{main:#x}"));
    assert_eq!(d["parent"], main_id);
    assert_eq!(d["frame"]["drawn_by"], "helix", "{:#}", d["frame"]);
    assert!(d["frame"]["title_bar_height"].as_u64().unwrap() > 0);
    assert_eq!(d["actions"]["move"]["allowed"], true, "{:#}", d["actions"]);

    // An override-redirect window (a menu): not in the shell's lists, but
    // inspectable, and nothing may move it.
    let menu = x.popup((50, 50), (80, 40));
    let or = window_where(&session, "no override-redirect window", |w| w["x11"]["window"] == format!("{menu:#x}"));
    assert_eq!(or["listed"], false);
    assert_eq!(or["x11"]["override_redirect"], true);
    assert_eq!(or["frame"]["drawn_by"], "none");
    assert_eq!(or["actions"]["move"]["allowed"], false);
    assert!(or["unlisted_because"].is_string());

    if let Some(out) = helixctl(&session, &["windows"]) {
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains(&format!("X11 window manager: {}", if wm == "helix" { "Helix's own" } else { "Smithay's" })), "{text}");
        assert!(text.contains(&format!("x11/{wm} OR")), "{text}");
        eprintln!("helixctl windows:\n{text}");
        let out = helixctl(&session, &["window", &main_id.to_string()]).unwrap();
        eprintln!("helixctl window {main_id}:\n{}", String::from_utf8_lossy(&out.stdout));
    }
}

/// Run by [`sandboxed_callers`] inside the sandbox: ask, and print the
/// answer or the error.
#[test]
fn sandboxed_caller_helper() {
    let Ok(address) = std::env::var("HELIX_INSPECT_BUS") else { return };
    match call_on(&address, "ListWindows", None) {
        Ok(_) => println!("ANSWER allowed"),
        Err(err) => println!("ANSWER refused {err}"),
    }
}

/// A compiled `org.gnome.shell` schema with only `development-tools`
/// (GNOME's default: true), so the test does not depend on GNOME Shell.
fn shell_schema(dir: &std::path::Path) -> bool {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join("org.gnome.shell.gschema.xml"),
        r#"<schemalist><schema id="org.gnome.shell" path="/org/gnome/shell/"><key name="development-tools" type="b"><default>true</default></key></schema></schemalist>"#,
    )
    .unwrap();
    Command::new("glib-compile-schemas").arg(dir).status().is_ok_and(|s| s.success())
}

/// Ask from inside a bwrap sandbox (another root, as Flatpak's); `None`
/// when bwrap cannot run here.
fn ask_sandboxed(session: &HeadlessSession, helper: &str) -> Option<String> {
    let address = session.bus().address().to_owned();
    let socket = address.strip_prefix("unix:path=")?.split(',').next()?.to_owned();
    let me = std::env::current_exe().unwrap();
    let mut cmd = Command::new("bwrap");
    cmd.args(["--ro-bind", "/usr", "/usr", "--symlink", "usr/lib", "/lib", "--symlink", "usr/lib64", "/lib64", "--symlink", "usr/bin", "/bin"]);
    cmd.args(["--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp"]);
    cmd.arg("--bind").arg(&socket).arg(&socket);
    cmd.arg("--ro-bind").arg(&me).arg("/test");
    cmd.args(["--unshare-pid", "--die-with-parent", "/test", "--exact", helper, "--nocapture", "--test-threads=1"]);
    cmd.env("HELIX_INSPECT_BUS", &address);
    let out = cmd.output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    // After libtest's "test … " on the same line.
    let answer = text.lines().find_map(|l| l.split_once("ANSWER ")).map(|(_, a)| a.to_owned());
    if answer.is_none() {
        eprintln!("bwrap cannot run here ({}); skipping", String::from_utf8_lossy(&out.stderr).trim());
    }
    answer
}

#[test]
fn sandboxed_callers() {
    let schemas = std::env::temp_dir().join(format!("helix-inspect-schemas-{}", std::process::id()));
    if !shell_schema(&schemas) {
        eprintln!("glib-compile-schemas is not installed; skipping");
        return;
    }
    let env = || vec![("GSETTINGS_SCHEMA_DIR".to_owned(), schemas.to_string_lossy().into_owned())];
    // development-tools off: a sandboxed caller is refused, this one not.
    let settings = "[org/gnome/shell]\ndevelopment-tools=false\n";
    let Some(session) = HeadlessSession::start(Options { comp: &comp(), shell: None, size: (800, 600), settings, env: env() }) else { return };
    assert!(call_on(session.bus().address(), "ListWindows", None).is_ok(), "an unsandboxed caller of the user was refused");
    let Some(answer) = ask_sandboxed(&session, "sandboxed_caller_helper") else { return };
    assert!(answer.starts_with("refused org.freedesktop.DBus.Error.AccessDenied"), "{answer}");
    drop(session);
    // On (GNOME's default, where GNOME Shell lets sandboxed apps in):
    // still refused (helixdesktop/desktop#337).
    let Some(session) = HeadlessSession::start(Options { comp: &comp(), shell: None, size: (800, 600), settings: "", env: env() }) else { return };
    assert!(call_on(session.bus().address(), "ListWindows", None).is_ok(), "an unsandboxed caller of the user was refused");
    let Some(answer) = ask_sandboxed(&session, "sandboxed_caller_helper") else { return };
    assert!(answer.starts_with("refused org.freedesktop.DBus.Error.AccessDenied"), "{answer}");
    // Nor may it Watch (WindowChanged goes only to watchers).
    let answer = ask_sandboxed(&session, "sandboxed_watch_helper").expect("bwrap ran a moment ago");
    assert!(answer.starts_with("refused org.freedesktop.DBus.Error.AccessDenied"), "{answer}");
    let _ = std::fs::remove_dir_all(&schemas);
}

/// Start `PickWindow` on another thread; its result comes on the channel.
fn start_pick(session: &HeadlessSession) -> std::sync::mpsc::Receiver<Result<String, String>> {
    let (tx, rx) = std::sync::mpsc::channel();
    let address = session.bus().address().to_owned();
    std::thread::spawn(move || {
        let _ = tx.send(call_on(&address, "PickWindow", None));
    });
    rx
}

/// Wait for the shell's picker to cover the screen: the pointer at
/// `(x, y)` is then no longer over `surface`.
fn picker_up(session: &mut HeadlessSession, c: &mut common::Client, surface: &wayland_client::protocol::wl_surface::WlSurface, (x, y): (i32, i32)) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        session.input(&format!("move {} {y}", x + 1));
        session.input(&format!("move {x} {y}"));
        c.roundtrip();
        if c.state.pointer.as_ref() != Some(surface) {
            // The overlay is mapped; give it its first frame.
            std::thread::sleep(Duration::from_millis(200));
            return;
        }
        assert!(Instant::now() < deadline, "the shell's picker never came up");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn picking_a_window() {
    let Some(shell) = sibling_binary("helix-shell") else {
        eprintln!("helix-shell not built; skipping");
        return;
    };
    let Some(mut session) = HeadlessSession::start(Options { comp: &comp(), shell: Some(&shell), size: (1280, 800), settings: "", env: Vec::new() }) else { return };
    let mut c = common::connect(&session);
    let (t, ()) = c.toplevel((500, 400), |_, t| t.toplevel.set_title("Pick me".into()));
    let surface = t.surface.clone();
    let id = window_where(&session, "no window to pick", |w| w["title"] == "Pick me")["id"].as_u64().unwrap();
    let g = json(&session, "GetWindow", Some(id as u32))["geometry"].clone();
    let center = ((g["x"].as_i64().unwrap() + g["width"].as_i64().unwrap() / 2) as i32, (g["y"].as_i64().unwrap() + g["height"].as_i64().unwrap() / 2) as i32);
    // Its middle (the shell's panel and dock are above other places).
    session.input(&format!("move {} {}", center.0, center.1));
    c.until("the pointer is not over the window", |s| s.pointer.as_ref() == Some(&surface));
    let at = center;

    // A click picks the window under it.
    let deadline = Instant::now() + Duration::from_secs(30);
    let picked = loop {
        let result = start_pick(&session);
        // The shell may not serve the pick yet just after it started.
        if let Ok(Err(err)) = result.recv_timeout(Duration::from_millis(300)) {
            assert!(Instant::now() < deadline, "the shell never picked: {err}");
            std::thread::sleep(Duration::from_millis(200));
            continue;
        }
        picker_up(&mut session, &mut c, &surface, at);
        session.input(&format!("click {} {}", at.0, at.1));
        break result.recv_timeout(Duration::from_secs(10)).expect("no answer to the pick");
    };
    assert_eq!(picked, Ok(id.to_string()));

    // Escape cancels.
    session.input(&format!("move {} {}", at.0, at.1));
    c.roundtrip();
    let result = start_pick(&session);
    picker_up(&mut session, &mut c, &surface, at);
    session.input("tap 1");
    let cancelled = result.recv_timeout(Duration::from_secs(10)).expect("no answer to the cancelled pick");
    assert!(cancelled.as_ref().is_err_and(|e| e.contains("cancelled")), "{cancelled:?}");

    // A tap picks too.
    session.input(&format!("move {} {}", at.0, at.1));
    c.roundtrip();
    let result = start_pick(&session);
    picker_up(&mut session, &mut c, &surface, at);
    session.input(&format!("touch down {} {}", at.0, at.1));
    session.input("touch up");
    assert_eq!(result.recv_timeout(Duration::from_secs(10)).expect("no answer to the tapped pick"), Ok(id.to_string()));

    // GNOME's org.gnome.Shell.Introspect, served by the shell from the
    // same windows.
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let windows: std::collections::HashMap<u64, std::collections::HashMap<String, zbus::zvariant::OwnedValue>> = rt.block_on(async {
        let conn = zbus::connection::Builder::address(session.bus().address()).unwrap().build().await.unwrap();
        let reply = conn.call_method(Some("org.gnome.Shell.Introspect"), "/org/gnome/Shell/Introspect", Some("org.gnome.Shell.Introspect"), "GetWindows", &()).await.unwrap();
        reply.body().deserialize().unwrap()
    });
    let mine = windows.get(&id).expect("the window is in GetWindows");
    assert_eq!(String::try_from(mine["title"].try_clone().unwrap()).unwrap(), "Pick me");
    assert_eq!(u32::try_from(mine["client-type"].try_clone().unwrap()).unwrap(), 0);
}
