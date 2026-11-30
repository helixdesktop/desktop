//! The shell's UI thread stays responsive at login (helixdesktop/desktop#309;
//! helixdesktop/spec `contracts/wayland/README.md`, "Favorites and app
//! folders": the shell never waits for its reading of the installed apps):
//! in a headless Helix session with two monitors, where reading the
//! installed apps is slow (as it is on a spinning disk at login, when
//! everything else starts too: 13–19 s on the reporter's machine) and many
//! windows open while the shell starts, no piece of UI work (as the
//! shell's watchdog times it) takes over [`BOUND`]. The slow reading is
//! made here by many desktop files.
//!
//! Before the fix, the first `wl_output.done` updated the dock, which read
//! the installed apps on the UI thread while the reading started at launch
//! was still going (waiting for it on GIO's lock, then reading again).
//!
//! It also checks that what the late reading brings shows: a window whose
//! app id is only a desktop file's `StartupWMClass` gets that app's dock
//! item once the apps are read.
//!
//! Needs helix-comp built next to this test; skipped otherwise.

use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use helix_test_support::headless::{sibling_binary, HeadlessSession, Options};
use smithay_client_toolkit::reexports::client::globals::{registry_queue_init, GlobalListContents};
use smithay_client_toolkit::reexports::client::protocol::{wl_buffer, wl_compositor, wl_registry, wl_shm, wl_shm_pool, wl_surface};
use smithay_client_toolkit::reexports::client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use smithay_client_toolkit::reexports::protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

/// No UI work at login may take longer than this.
const BOUND: Duration = Duration::from_millis(500);

/// Desktop files: enough that reading them takes seconds.
const APPS: usize = 20_000;

/// Windows opening while the shell starts.
const WINDOWS: usize = 30;

/// The app whose windows are known by its `StartupWMClass` only.
const CLASSED: &str = "org.example.Classed";
const CLASS: &str = "ClassedWindow";

#[derive(Default)]
struct State {
    configured: Vec<xdg_surface::XdgSurface>,
}

macro_rules! quiet {
    ($($iface:ty),*) => {$(
        impl Dispatch<$iface, ()> for State {
            fn event(_: &mut Self, _: &$iface, _: <$iface as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
        }
    )*};
}
quiet!(wl_compositor::WlCompositor, wl_surface::WlSurface, wl_shm::WlShm, wl_shm_pool::WlShmPool, wl_buffer::WlBuffer, xdg_toplevel::XdgToplevel);

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(_: &mut Self, _: &wl_registry::WlRegistry, _: wl_registry::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}
impl Dispatch<xdg_wm_base::XdgWmBase, ()> for State {
    fn event(_: &mut Self, base: &xdg_wm_base::XdgWmBase, event: xdg_wm_base::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            base.pong(serial);
        }
    }
}
impl Dispatch<xdg_surface::XdgSurface, ()> for State {
    fn event(state: &mut Self, surface: &xdg_surface::XdgSurface, event: xdg_surface::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_surface::Event::Configure { serial } = event {
            surface.ack_configure(serial);
            state.configured.push(surface.clone());
        }
    }
}

/// Many desktop files, a few of them favorites, and one app known to
/// windows by its `StartupWMClass`.
fn prepare(home: &Path) {
    let dir = home.join(".local/share/applications");
    std::fs::create_dir_all(&dir).unwrap();
    for i in 0..APPS {
        let entry = format!("[Desktop Entry]\nType=Application\nName=App {i}\nExec=true\nIcon=app-{i}\nCategories=Utility;\n");
        std::fs::write(dir.join(format!("org.example.App{i}.desktop")), entry).unwrap();
    }
    let entry = format!("[Desktop Entry]\nType=Application\nName=Classed\nExec=true\nStartupWMClass={CLASS}\n");
    std::fs::write(dir.join(format!("{CLASSED}.desktop")), entry).unwrap();
}

/// A client with `WINDOWS` mapped windows (one of them `CLASS`'s).
struct Client {
    _conn: Connection,
    queue: EventQueue<State>,
    state: State,
    _windows: Vec<(wl_surface::WlSurface, xdg_surface::XdgSurface, xdg_toplevel::XdgToplevel, wl_buffer::WlBuffer)>,
}

fn open_windows(session: &HeadlessSession) -> Client {
    let conn = Connection::from_socket(UnixStream::connect(&session.wayland_display).unwrap()).unwrap();
    let (globals, mut queue) = registry_queue_init::<State>(&conn).unwrap();
    let qh = queue.handle();
    let compositor: wl_compositor::WlCompositor = globals.bind(&qh, 4..=6, ()).unwrap();
    let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ()).unwrap();
    let base: xdg_wm_base::XdgWmBase = globals.bind(&qh, 1..=6, ()).unwrap();
    let mut state = State::default();
    let mut pending = Vec::new();
    for i in 0..WINDOWS {
        let surface = compositor.create_surface(&qh, ());
        let xdg = base.get_xdg_surface(&surface, &qh, ());
        let toplevel = xdg.get_toplevel(&qh, ());
        toplevel.set_title(format!("Window {i}"));
        toplevel.set_app_id(if i == 0 { CLASS.to_owned() } else { format!("org.example.App{i}") });
        surface.commit();
        pending.push((surface, xdg, toplevel));
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    while state.configured.len() < WINDOWS {
        assert!(Instant::now() < deadline, "the windows were not configured");
        queue.roundtrip(&mut state).unwrap();
    }
    // A small picture each: mapped.
    let (w, h) = (64, 48);
    let bytes = vec![0x80u8; (w * h * 4) as usize];
    let path = session.home().join("tmp/buffer");
    std::fs::write(&path, &bytes).unwrap();
    let file = std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap();
    let pool = shm.create_pool(file.as_fd(), bytes.len() as i32, &qh, ());
    let windows = pending
        .into_iter()
        .map(|(surface, xdg, toplevel)| {
            let buffer = pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Argb8888, &qh, ());
            surface.attach(Some(&buffer), 0, 0);
            surface.damage_buffer(0, 0, w, h);
            surface.commit();
            (surface, xdg, toplevel, buffer)
        })
        .collect();
    queue.roundtrip(&mut state).unwrap();
    Client { _conn: conn, queue, state, _windows: windows }
}

/// Every piece of UI work the watchdog logged as slow: (what, ms, line).
fn stalls(log: &str) -> Vec<(String, u64, String)> {
    log.lines()
        .filter(|l| l.contains("helix_shell::watchdog") && l.contains("UI thread was busy"))
        .filter_map(|l| {
            let ms = l.split(" ms=").nth(1)?.split_whitespace().next()?.parse().ok()?;
            let what = l.split("what=").nth(1)?.split(" ms=").next()?.to_owned();
            Some((what, ms, l.to_owned()))
        })
        .collect()
}

#[test]
fn the_ui_thread_does_not_stall_at_a_busy_login() {
    let Some(comp) = sibling_binary("helix-comp") else {
        eprintln!("helix-comp is not built next to this test; skipped");
        return;
    };
    let shell = std::path::PathBuf::from(env!("CARGO_BIN_EXE_helix-shell"));
    let favorites: Vec<String> = (1..6).map(|i| format!("'org.example.App{i}.desktop'")).collect();
    let settings = format!("[org/gnome/shell]\nfavorite-apps=[{}]\n[org/gnome/desktop/interface]\nenable-hot-corners=false\n", favorites.join(", "));
    let env = vec![
        ("HELIX_HEADLESS_OUTPUTS".to_owned(), "2".to_owned()),
        // Every slow piece of work is logged, not only a warning now and then.
        ("RUST_LOG".to_owned(), "info,helix_shell::watchdog=debug,helix_shell::ui::dock=debug".to_owned()),
    ];
    let started = Instant::now();
    let Some(session) = HeadlessSession::start_prepared(Options { comp: &comp, shell: Some(&shell), size: (1280, 800), settings: &settings, env }, prepare) else { return };
    // The windows open while the shell starts.
    let mut client = open_windows(&session);
    assert!(session.wait_for_log("shell UI running", Duration::from_secs(60)), "the shell did not start:\n{}", session.log());
    assert!(session.wait_for_log("installed apps read", Duration::from_secs(120)), "the installed apps were not read:\n{}", session.log());
    // What the reading brings is shown: the classed window's app gets
    // its item (favorites, running apps, the classed one).
    let deadline = Instant::now() + Duration::from_secs(20);
    let shown = |log: &str| log.lines().any(|l| l.contains("dock items") && l.split_whitespace().any(|w| w.trim_start_matches("apps=") == CLASSED));
    while !shown(&session.log()) {
        assert!(Instant::now() < deadline, "no dock item for {CLASSED} (by its StartupWMClass) after the apps were read:\n{}", session.log());
        client.queue.roundtrip(&mut client.state).unwrap();
        std::thread::sleep(Duration::from_millis(100));
    }
    // A little longer: work done after the reading counts too.
    let settle = Instant::now() + Duration::from_secs(2);
    while Instant::now() < settle {
        client.queue.roundtrip(&mut client.state).unwrap();
        std::thread::sleep(Duration::from_millis(100));
    }
    let log = session.log();
    let read = log.lines().find(|l| l.contains("installed apps read")).unwrap_or_default().to_owned();
    let stalls = stalls(&log);
    for (what, ms, _) in &stalls {
        eprintln!("UI work: {what} {ms} ms");
    }
    eprintln!("{read}");
    eprintln!("login took {} ms", started.elapsed().as_millis());
    let worst = stalls.iter().max_by_key(|(_, ms, _)| *ms);
    if let Some((what, ms, line)) = worst {
        assert!(*ms <= BOUND.as_millis() as u64, "the UI thread was busy {ms} ms ({what}), over {} ms:\n{line}", BOUND.as_millis());
    }
}
