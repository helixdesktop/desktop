//! `helixctl`: a live window inspector for Helix (helixdesktop/desktop#314),
//! like `hyprctl clients`, `niri msg windows` or `xprop`. A thin client of
//! the compositor's `org.helixdesktop.Windows` (helixdesktop/spec
//! `contracts/dbus/org.helixdesktop.Windows.md`): the compositor decides
//! who may look and describes each window as JSON; this prints it as a
//! table, as `key: value` lines, or as the JSON itself (`--json`, the
//! stable output).

use std::collections::BTreeMap;
use std::io::Write;
use std::time::{Duration, Instant};

use serde_json::Value as Json;

const BUS: &str = "org.helixdesktop.Windows";
const PATH: &str = "/org/helixdesktop/Windows";
const IFACE: &str = "org.helixdesktop.Windows";

const USAGE: &str = "\
Usage: helixctl [--json] COMMAND [ARGS]

Inspect Helix's live windows: what each app asked for and what Helix
decided (geometry, frame, workspace, which moves are allowed and why).

Commands:
  windows            Every window, topmost first, as a table
  window [ID]        All of one window's properties (default: the focused one)
  active             The focused window's properties
  pick               Click or tap a window (Esc or a right click cancels),
                     then show its properties
  outputs            The monitors
  workspaces         The workspaces
  info               The compositor: which X11 window manager runs
                     (Helix's own with HELIX_XWM=helix, or Smithay's),
                     Xwayland's display

Options:
  --json             Print the compositor's JSON (the stable format)
  --watch            With window, active or pick: keep printing what changes
                     and the window's new Wayland requests (Ctrl+C stops)
  --interval MS      How often --watch asks when the compositor cannot say
                     when a window changed, and with --all (default 250)
  --all              With --watch: also changes that happen all the time
                     (commit counts, how long ago things happened)
  -h, --help         This help
  -V, --version      helixctl's version

Only the session's user may look, and only from outside an app sandbox
(Flatpak, snap).
Window titles are shown; window contents and the clipboard never are.

With RUST_LOG=helix_comp::windows=debug in the compositor's environment,
each window's properties are also logged when it is mapped.

Exit status: 0 done, 1 failed, 2 usage error, 3 not allowed, 4 cancelled.
";

#[derive(Debug, Clone, PartialEq)]
enum Command {
    Windows,
    Window(Option<u32>),
    Active,
    Pick,
    Outputs,
    Workspaces,
    Info,
    Help,
    Version,
}

#[derive(Debug, Clone, PartialEq)]
struct Args {
    command: Command,
    json: bool,
    watch: bool,
    all: bool,
    interval: Duration,
}

fn parse(argv: &[String]) -> Result<Args, String> {
    let mut json = false;
    let mut watch = false;
    let mut all = false;
    let mut interval = Duration::from_millis(250);
    let mut words = Vec::new();
    let mut it = argv.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--json" | "-j" => json = true,
            "--watch" | "-w" => watch = true,
            "--all" => all = true,
            "--interval" => {
                let ms: u64 = it.next().and_then(|v| v.parse().ok()).filter(|ms| *ms >= 10).ok_or("--interval takes milliseconds (10 or more)")?;
                interval = Duration::from_millis(ms);
            }
            "-h" | "--help" => return Ok(Args { command: Command::Help, json, watch, all, interval }),
            "-V" | "--version" => return Ok(Args { command: Command::Version, json, watch, all, interval }),
            flag if flag.starts_with('-') && flag.len() > 1 => return Err(format!("unknown option {flag}")),
            word => words.push(word.to_owned()),
        }
    }
    let mut words = words.into_iter();
    let command = match words.next().as_deref() {
        None => return Err("a command is needed".into()),
        Some("windows" | "clients" | "list") => Command::Windows,
        Some("window") => Command::Window(match words.next() {
            Some(id) => Some(parse_id(&id)?),
            None => None,
        }),
        Some("active" | "activewindow") => Command::Active,
        Some("pick") => Command::Pick,
        Some("outputs" | "monitors") => Command::Outputs,
        Some("workspaces") => Command::Workspaces,
        Some("info") => Command::Info,
        Some("help") => Command::Help,
        Some(other) => return Err(format!("unknown command {other}")),
    };
    if let Some(extra) = words.next() {
        return Err(format!("unexpected {extra}"));
    }
    if watch && !matches!(command, Command::Window(_) | Command::Active | Command::Pick) {
        return Err("--watch goes with window, active or pick".into());
    }
    Ok(Args { command, json, watch, all, interval })
}

/// A window id, in decimal (as listed) or `0x` hex.
fn parse_id(word: &str) -> Result<u32, String> {
    let parsed = match word.strip_prefix("0x") {
        Some(hex) => u32::from_str_radix(hex, 16).ok(),
        None => word.parse().ok(),
    };
    parsed.filter(|id| *id > 0).ok_or_else(|| format!("not a window id: {word}"))
}

/// A failure: its message and exit status.
#[derive(Debug)]
struct Failure(String, i32);

fn failure(err: zbus::Error) -> Failure {
    match err {
        zbus::Error::MethodError(name, message, _) => {
            let message = message.unwrap_or_else(|| name.to_string());
            match name.as_str() {
                "org.freedesktop.DBus.Error.AccessDenied" => Failure(message, 3),
                "org.freedesktop.DBus.Error.ServiceUnknown" | "org.freedesktop.DBus.Error.NameHasNoOwner" => {
                    Failure("Helix's compositor is not running on this session bus (no org.helixdesktop.Windows)".into(), 1)
                }
                "org.freedesktop.DBus.Error.UnknownMethod" | "org.freedesktop.DBus.Error.UnknownObject" | "org.freedesktop.DBus.Error.UnknownInterface" => {
                    Failure(format!("the compositor does not offer this (too old?): {message}"), 1)
                }
                _ if message == "Operation was cancelled" => Failure("cancelled".into(), 4),
                _ => Failure(message, 1),
            }
        }
        other => Failure(format!("cannot reach Helix's compositor: {other}"), 1),
    }
}

/// Call `method` (with `id`, if given) and parse its JSON.
async fn call(conn: &zbus::Connection, method: &str, id: Option<u32>) -> Result<Json, Failure> {
    let reply = match id {
        Some(id) => conn.call_method(Some(BUS), PATH, Some(IFACE), method, &(id,)).await,
        None => conn.call_method(Some(BUS), PATH, Some(IFACE), method, &()).await,
    }
    .map_err(failure)?;
    let text: String = reply.body().deserialize().map_err(|e| Failure(format!("a reply not understood: {e}"), 1))?;
    serde_json::from_str(&text).map_err(|e| Failure(format!("a reply not understood: {e}"), 1))
}

async fn pick(conn: &zbus::Connection) -> Result<u32, Failure> {
    let reply = conn.call_method(Some(BUS), PATH, Some(IFACE), "PickWindow", &()).await.map_err(failure)?;
    reply.body().deserialize().map_err(|e| Failure(format!("a reply not understood: {e}"), 1))
}

// ----- Text output -------------------------------------------------------------

fn s<'a>(value: &'a Json, path: &[&str]) -> &'a Json {
    path.iter().fold(value, |v, key| &v[*key])
}

fn str_or<'a>(value: &'a Json, default: &'a str) -> &'a str {
    value.as_str().unwrap_or(default)
}

/// One cell: a value as plain text (`-` for none).
fn plain(value: &Json) -> String {
    match value {
        Json::Null => "-".into(),
        Json::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// What kind of client shows a window: `wayland`, or `x11/<window
/// manager>`, with `!or` for override-redirect.
fn kind(w: &Json) -> String {
    match w["kind"].as_str() {
        Some("x11") => {
            let wm = str_or(&w["x11"]["window_manager"], "?");
            if w["x11"]["override_redirect"].as_bool() == Some(true) {
                format!("x11/{wm} OR")
            } else {
                format!("x11/{wm}")
            }
        }
        Some(other) => other.to_owned(),
        None => "?".into(),
    }
}

/// Short state flags: F focused, M minimized, W on another workspace,
/// H hidden from the shell's lists, A always on top, ! wants attention,
/// and maximized/fullscreen/tiled.
fn flags(w: &Json) -> String {
    let mut out = String::new();
    for (key, flag) in [("focused", 'F'), ("minimized", 'M'), ("on_other_workspace", 'W'), ("always_on_top", 'A'), ("wants_attention", '!')] {
        if w[key].as_bool() == Some(true) {
            out.push(flag);
        }
    }
    if w["listed"].as_bool() == Some(false) {
        out.push('H');
    }
    match w["taken_over"].as_str() {
        Some("maximized") => out.push_str(" max"),
        Some("fullscreen") => out.push_str(" full"),
        Some("tiled_left") => out.push_str(" left"),
        Some("tiled_right") => out.push_str(" right"),
        _ => {}
    }
    if out.is_empty() {
        "-".into()
    } else {
        out.trim().to_owned()
    }
}

fn geometry(g: &Json) -> String {
    match (g["width"].as_i64(), g["height"].as_i64(), g["x"].as_i64(), g["y"].as_i64()) {
        (Some(w), Some(h), Some(x), Some(y)) => format!("{w}x{h}{x:+}{y:+}"),
        _ => "-".into(),
    }
}

/// Up to `max` characters of `text`.
fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_owned()
    } else {
        text.chars().take(max.saturating_sub(1)).collect::<String>() + "…"
    }
}

/// `rows` as columns, the last one not padded.
fn table(rows: &[Vec<String>]) -> String {
    let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
    let widths: Vec<usize> = (0..columns).map(|c| rows.iter().filter_map(|r| r.get(c)).map(|cell| cell.chars().count()).max().unwrap_or(0)).collect();
    let mut out = String::new();
    for row in rows {
        let mut line = String::new();
        for (c, cell) in row.iter().enumerate() {
            if c + 1 == row.len() {
                line.push_str(cell);
            } else {
                line.push_str(cell);
                line.push_str(&" ".repeat(widths[c] - cell.chars().count() + 2));
            }
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

/// The `windows` table, after a line about the X11 window manager.
fn windows_text(windows: &Json, info: Option<&Json>) -> String {
    let mut out = String::new();
    if let Some(info) = info {
        out.push_str(&info_line(info));
        out.push('\n');
    }
    let mut rows = vec![["ID", "KIND", "FLAGS", "FRAME", "GEOMETRY", "WS", "APP", "TITLE"].map(String::from).to_vec()];
    for w in windows.as_array().into_iter().flatten() {
        let app = w["desktop_file"].as_str().map(|d| d.trim_end_matches(".desktop").to_owned()).unwrap_or_else(|| plain(&w["app_id"]));
        rows.push(vec![
            plain(&w["id"]),
            kind(w),
            flags(w),
            str_or(&w["frame"]["drawn_by"], "-").to_owned(),
            geometry(&w["geometry"]),
            plain(&w["workspace"]),
            clip(&app, 32),
            clip(str_or(&w["title"], ""), 60),
        ]);
    }
    out.push_str(&table(&rows));
    out.push_str("FLAGS: F focused, M minimized, W on another workspace, A always on top, ! wants attention, H not in the shell's lists\n");
    out
}

fn info_line(info: &Json) -> String {
    let wm = match info["x11_window_manager"].as_str() {
        Some("helix") => "Helix's own (HELIX_XWM=helix)".to_owned(),
        Some("smithay") => "Smithay's".to_owned(),
        Some(other) => other.to_owned(),
        None => format!("none running (would be {})", if info["x11_window_manager_selected"].as_str() == Some("helix") { "Helix's own" } else { "Smithay's" }),
    };
    let display = info["xwayland_display"].as_str().map(|d| format!(", Xwayland {d}")).unwrap_or_default();
    format!("X11 window manager: {wm}{display}")
}

/// `value` as `path: value` lines, nested objects joined with dots;
/// arrays of plain values on one line.
fn flatten(value: &Json) -> BTreeMap<String, String> {
    fn walk(prefix: &str, value: &Json, out: &mut BTreeMap<String, String>) {
        let join = |key: &str| if prefix.is_empty() { key.to_owned() } else { format!("{prefix}.{key}") };
        match value {
            Json::Object(map) if !map.is_empty() => {
                for (key, v) in map {
                    walk(&join(key), v, out);
                }
            }
            Json::Array(items) if items.iter().any(|i| i.is_object()) => {
                for (i, item) in items.iter().enumerate() {
                    walk(&join(&i.to_string()), item, out);
                }
                if items.is_empty() {
                    out.insert(prefix.to_owned(), "[]".into());
                }
            }
            other => {
                out.insert(prefix.to_owned(), other.to_string());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk("", value, &mut out);
    out
}

/// Keys that change all the time, left out of `--watch` unless `--all`.
fn busy(key: &str) -> bool {
    key.ends_with("ms_ago") || key == "surface.commits" || key == "surface.frame_callbacks_pending"
}

/// A window's logged Wayland requests (`wayland.requests`), oldest first.
fn requests(w: &Json) -> &[Json] {
    w["wayland"]["requests"].as_array().map_or(&[], Vec::as_slice)
}

/// `w` without its request log, which is shown on lines of its own (and
/// whose ages change all the time).
fn without_requests(w: &Json) -> std::borrow::Cow<'_, Json> {
    if w["wayland"].get("requests").is_none() {
        return std::borrow::Cow::Borrowed(w);
    }
    let mut w = w.clone();
    if let Some(wayland) = w["wayland"].as_object_mut() {
        wayland.remove("requests");
    }
    std::borrow::Cow::Owned(w)
}

/// One logged request: `xdg_toplevel.resize(serial=12, edges=bottom_right)
/// → granted (a pointer grab)`.
fn request_line(r: &Json) -> String {
    let args: Vec<String> = r["args"].as_object().into_iter().flatten().map(|(k, v)| format!("{k}={}", plain(v))).collect();
    let why = r["why"].as_str().map(|w| format!(" ({w})")).unwrap_or_default();
    format!("{}({}) → {}{why}", str_or(&r["request"], "?"), args.join(", "), str_or(&r["result"], "?"))
}

/// A window's properties, the most telling first.
fn window_text(w: &Json) -> String {
    let mut out = String::new();
    let _ = std::fmt::Write::write_fmt(
        &mut out,
        format_args!(
            "Window {} ({}): {}\n",
            plain(&w["id"]),
            kind(w),
            clip(str_or(&w["title"], ""), 100),
        ),
    );
    let flat = flatten(&without_requests(w));
    let width = flat.keys().map(|k| k.chars().count()).max().unwrap_or(0);
    for (key, value) in &flat {
        out.push_str(&format!("  {key:width$}  {value}\n"));
    }
    let requests = requests(w);
    if !requests.is_empty() {
        out.push_str("  wayland.requests (oldest first):\n");
        for r in requests {
            let ago = r["ms_ago"].as_u64().map_or_else(|| "?".to_owned(), |ms| format!("{:.1}", ms as f64 / 1000.0));
            out.push_str(&format!("    {ago:>7} s ago  {}\n", request_line(r)));
        }
    }
    out
}

/// The requests logged in `now` since `before`, oldest first.
fn new_requests<'a>(before: &Json, now: &'a Json) -> impl Iterator<Item = &'a Json> {
    let seen = requests(before).last().and_then(|r| r["seq"].as_u64());
    requests(now).iter().filter(move |r| seen.is_none_or(|seen| r["seq"].as_u64().is_some_and(|seq| seq > seen)))
}

fn outputs_text(outputs: &Json) -> String {
    let mut rows = vec![["NAME", "GEOMETRY", "SCALE", "MODE", "PRIMARY", "DESCRIPTION"].map(String::from).to_vec()];
    for o in outputs.as_array().into_iter().flatten() {
        let mode = match (o["mode"]["width"].as_i64(), o["mode"]["height"].as_i64(), o["mode"]["refresh_mhz"].as_i64()) {
            (Some(w), Some(h), Some(r)) => format!("{w}x{h}@{:.2}", r as f64 / 1000.0),
            _ => "-".into(),
        };
        rows.push(vec![plain(&o["name"]), geometry(&o["geometry"]), plain(&o["scale"]), mode, if o["primary"].as_bool() == Some(true) { "yes" } else { "" }.into(), plain(&o["description"])]);
    }
    table(&rows)
}

fn print(text: &str) {
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(text.as_bytes());
    let _ = stdout.flush();
}

fn print_json(value: &Json) {
    print(&format!("{}\n", serde_json::to_string_pretty(value).unwrap_or_default()));
}

/// `WindowChanged` signals, after `Watch(id)`; `None` when the compositor
/// has no `Watch` (older than interface version 2), so `--watch` polls.
async fn subscribe(conn: &zbus::Connection, id: u32) -> Result<Option<zbus::MessageStream>, Failure> {
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface(IFACE)
        .and_then(|r| r.path(PATH))
        .and_then(|r| r.member("WindowChanged"))
        .map_err(|e| Failure(e.to_string(), 1))?
        .build();
    let signals = zbus::MessageStream::for_match_rule(rule, conn, None).await.map_err(failure)?;
    match conn.call_method(Some(BUS), PATH, Some(IFACE), "Watch", &(id,)).await {
        Ok(_) => Ok(Some(signals)),
        Err(zbus::Error::MethodError(name, _, _)) if name.as_str() == "org.freedesktop.DBus.Error.UnknownMethod" => Ok(None),
        Err(err) => Err(failure(err)),
    }
}

/// Wait for `WindowChanged(id)`.
async fn changed(signals: &mut zbus::MessageStream, id: u32) -> Result<(), Failure> {
    use futures_util::StreamExt;
    while let Some(message) = signals.next().await {
        let Ok(message) = message else { continue };
        if message.body().deserialize::<u32>().is_ok_and(|changed| changed == id) {
            return Ok(());
        }
    }
    Err(Failure("lost the session bus".into(), 1))
}

/// Print `id`'s changes until it goes away. The compositor says when it
/// changed (`WindowChanged`); with `--all` (changes that happen all the
/// time) or an older compositor, it is asked every `--interval`.
async fn watch(conn: &zbus::Connection, id: u32, args: &Args) -> Result<(), Failure> {
    let start = Instant::now();
    let mut signals = if args.all { None } else { subscribe(conn, id).await? };
    let mut last = call(conn, "GetWindow", Some(id)).await?;
    if args.json {
        print(&format!("{}\n", serde_json::to_string(&last).unwrap_or_default()));
    } else {
        print(&window_text(&last));
        print(&format!("Watching window {id} (Ctrl+C stops)…\n"));
    }
    loop {
        match signals.as_mut() {
            Some(signals) => changed(signals, id).await?,
            None => tokio::time::sleep(args.interval).await,
        }
        let now = match call(conn, "GetWindow", Some(id)).await {
            Ok(now) => now,
            Err(Failure(message, 1)) if message.starts_with("no window") => {
                print(&format!("{:+.1}s window {id} is gone\n", start.elapsed().as_secs_f64()));
                return Ok(());
            }
            Err(err) => return Err(err),
        };
        if args.json {
            if now != last {
                print(&format!("{}\n", serde_json::to_string(&now).unwrap_or_default()));
            }
        } else {
            let (before, after) = (flatten(&without_requests(&last)), flatten(&without_requests(&now)));
            let at = start.elapsed().as_secs_f64();
            for r in new_requests(&last, &now) {
                print(&format!("{at:+.1}s request {}\n", request_line(r)));
            }
            for (key, value) in &after {
                if before.get(key) != Some(value) && (args.all || !busy(key)) {
                    print(&format!("{at:+.1}s {key}: {} → {value}\n", before.get(key).map_or("(none)", String::as_str)));
                }
            }
            for key in before.keys().filter(|k| !after.contains_key(*k) && (args.all || !busy(k))) {
                print(&format!("{at:+.1}s {key}: {} → (none)\n", before[key]));
            }
        }
        last = now;
    }
}

async fn run(args: &Args) -> Result<(), Failure> {
    let conn = zbus::Connection::session().await.map_err(|e| Failure(format!("no session bus: {e}"), 1))?;
    let shown = |value: &Json| {
        if args.json {
            print_json(value);
        } else {
            print(&window_text(value));
        }
    };
    match args.command {
        Command::Windows => {
            let windows = call(&conn, "ListWindows", None).await?;
            if args.json {
                print_json(&windows);
            } else {
                let info = call(&conn, "GetCompositor", None).await.ok();
                print(&windows_text(&windows, info.as_ref()));
            }
        }
        Command::Window(_) | Command::Active if args.watch => {
            let given = if let Command::Window(id) = args.command { id } else { None };
            let id = match given {
                Some(id) => id,
                None => call(&conn, "GetActiveWindow", None).await?["id"].as_u64().unwrap_or(0) as u32,
            };
            watch(&conn, id, args).await?;
        }
        Command::Window(Some(id)) => shown(&call(&conn, "GetWindow", Some(id)).await?),
        Command::Window(None) | Command::Active => shown(&call(&conn, "GetActiveWindow", None).await?),
        Command::Pick => {
            if !args.json {
                eprintln!("Click or tap a window (Esc cancels)…");
            }
            let id = pick(&conn).await?;
            if args.watch {
                watch(&conn, id, args).await?;
            } else {
                shown(&call(&conn, "GetWindow", Some(id)).await?);
            }
        }
        Command::Outputs => {
            let outputs = call(&conn, "ListOutputs", None).await?;
            if args.json {
                print_json(&outputs);
            } else {
                print(&outputs_text(&outputs));
            }
        }
        Command::Workspaces => {
            let workspaces = call(&conn, "ListWorkspaces", None).await?;
            if args.json {
                print_json(&workspaces);
            } else {
                print(&format!("{} workspaces, active: {}\n", plain(s(&workspaces, &["count"])), plain(s(&workspaces, &["active"]))));
            }
        }
        Command::Info => {
            let info = call(&conn, "GetCompositor", None).await?;
            if args.json {
                print_json(&info);
            } else {
                print(&format!("{}\nHelix {}, {} backend, Xwayland scale {}\n", info_line(&info), plain(&info["version"]), plain(&info["backend"]), plain(&info["xwayland_scale"])));
            }
        }
        Command::Help | Command::Version => {}
    }
    Ok(())
}

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let args = match parse(&argv) {
        Ok(args) => args,
        Err(message) => {
            eprintln!("helixctl: {message}\n\n{USAGE}");
            std::process::exit(2);
        }
    };
    match args.command {
        Command::Help => {
            print(USAGE);
            return;
        }
        Command::Version => {
            print(&format!("helixctl {}\n", env!("CARGO_PKG_VERSION")));
            return;
        }
        _ => {}
    }
    let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("helixctl: {err}");
            std::process::exit(1);
        }
    };
    if let Err(Failure(message, code)) = runtime.block_on(run(&args)) {
        eprintln!("helixctl: {message}");
        std::process::exit(code);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(words: &[&str]) -> Result<Args, String> {
        parse(&words.iter().map(|w| w.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn commands_and_options() {
        assert_eq!(args(&["windows"]).unwrap().command, Command::Windows);
        assert!(args(&["--json", "windows"]).unwrap().json);
        assert_eq!(args(&["window", "12"]).unwrap().command, Command::Window(Some(12)));
        assert_eq!(args(&["window", "0x1f"]).unwrap().command, Command::Window(Some(31)));
        assert_eq!(args(&["window"]).unwrap().command, Command::Window(None));
        assert!(args(&["window", "abc"]).is_err());
        assert!(args(&["window", "0"]).is_err());
        let watched = args(&["pick", "--watch", "--interval", "100"]).unwrap();
        assert!(watched.watch);
        assert_eq!(watched.interval, Duration::from_millis(100));
        assert!(args(&["windows", "--watch"]).is_err(), "--watch is for one window");
        assert!(args(&[]).is_err());
        assert!(args(&["frobnicate"]).is_err());
        assert!(args(&["--frob", "windows"]).is_err());
        assert_eq!(args(&["--help"]).unwrap().command, Command::Help);
    }

    #[test]
    fn the_windows_table() {
        let windows = serde_json::json!([
            { "id": 7, "kind": "x11", "focused": true, "listed": true, "taken_over": "maximized", "frame": { "drawn_by": "helix" },
              "geometry": { "x": 0, "y": 34, "width": 800, "height": 566 }, "workspace": 0, "app_id": "XTerm", "desktop_file": null,
              "title": "xterm", "x11": { "window_manager": "helix", "override_redirect": false } },
            { "id": 8, "kind": "x11", "listed": false, "frame": { "drawn_by": "none" }, "geometry": { "x": 10, "y": 10, "width": 100, "height": 50 },
              "workspace": 0, "app_id": "XTerm", "title": "", "x11": { "window_manager": "helix", "override_redirect": true } },
            { "id": 9, "kind": "wayland", "listed": true, "minimized": true, "frame": { "drawn_by": "client" }, "geometry": null,
              "workspace": "all", "app_id": "org.gnome.Nautilus", "desktop_file": "org.gnome.Nautilus.desktop", "title": "Home" }
        ]);
        let info = serde_json::json!({ "x11_window_manager": "helix", "xwayland_display": ":1" });
        let text = windows_text(&windows, Some(&info));
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "X11 window manager: Helix's own (HELIX_XWM=helix), Xwayland :1");
        assert!(lines[1].starts_with("ID  KIND"), "{text}");
        assert!(lines[2].contains("x11/helix ") && lines[2].contains("F max") && lines[2].contains("800x566+0+34") && lines[2].ends_with("xterm"), "{text}");
        assert!(lines[3].contains("x11/helix OR") && lines[3].contains(" H "), "{text}");
        assert!(lines[4].contains("org.gnome.Nautilus") && lines[4].contains(" all ") && lines[4].contains(" M "), "{text}");
    }

    #[test]
    fn properties_flatten_to_lines() {
        let w = serde_json::json!({ "id": 3, "x11": { "net_wm_state": ["_NET_WM_STATE_ABOVE"], "wm_class": ["a", "B"] }, "activations": [{ "by": "the shell" }], "parent": null });
        let flat = flatten(&w);
        assert_eq!(flat["x11.net_wm_state"], "[\"_NET_WM_STATE_ABOVE\"]");
        assert_eq!(flat["activations.0.by"], "\"the shell\"");
        assert_eq!(flat["parent"], "null");
        assert!(busy("activations.0.ms_ago") && busy("surface.commits") && !busy("geometry.width"));
        assert_eq!(clip("abcdef", 4), "abc…");
    }

    #[test]
    fn requests_on_lines_of_their_own() {
        let entry = |seq: u64, request: &str| serde_json::json!({ "seq": seq, "ms_ago": 1500, "request": request, "args": { "serial": 12, "edges": "bottom_right" }, "result": "granted", "why": "a pointer grab" });
        let before = serde_json::json!({ "id": 3, "wayland": { "states": [], "requests": [entry(4, "xdg_toplevel.move")] } });
        let now = serde_json::json!({ "id": 3, "wayland": { "states": [], "requests": [entry(4, "xdg_toplevel.move"), entry(5, "xdg_toplevel.resize")] } });
        let text = window_text(&now);
        assert!(!text.contains("wayland.requests.0"), "{text}");
        assert!(text.contains("wayland.states"), "{text}");
        assert!(text.contains("wayland.requests (oldest first):\n"), "{text}");
        assert!(text.contains("1.5 s ago  xdg_toplevel.resize(edges=bottom_right, serial=12) → granted (a pointer grab)\n"), "{text}");
        // --watch: only the new one; the log is not in the key diff.
        let new: Vec<&Json> = new_requests(&before, &now).collect();
        assert_eq!(new.len(), 1);
        assert_eq!(new[0]["seq"], 5);
        assert_eq!(new_requests(&serde_json::json!({}), &now).count(), 2);
        assert!(!flatten(&without_requests(&now)).keys().any(|k| k.contains("requests")));
    }
}
