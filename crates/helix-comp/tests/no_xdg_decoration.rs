//! Helix does not offer `zxdg_decoration_manager_v1`, as mutter does not
//! (helixdesktop/desktop#316; helixdesktop/spec
//! `contracts/wayland/README.md`, "Window frames"): Wayland apps draw
//! their own frames, and Helix frames only X11 windows.
//!
//! Before the fix Helix offered the protocol and always answered
//! client-side, but Chromium gives some windows (`window.open` popups,
//! the Task Manager, "Use system title bar and borders") the native frame
//! whenever the manager exists: it asks for server-side decorations,
//! ignores the answer and draws no frame, so those windows had no title
//! bar or borders at all. Without the manager Chromium draws its own
//! frame and moves and resizes the window with `xdg_toplevel.move` and
//! `resize`, as the client here does.
//!
//! Runs the real `helix-comp` headless; needs `dbus-daemon` and Xwayland
//! (as every headless session), skipped otherwise.

use std::os::fd::AsFd;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use helix_test_support::headless::{HeadlessSession, Options};
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{wl_buffer, wl_compositor, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};

/// The (only) virtual monitor's size.
const SIZE: (i32, i32) = (1280, 800);
/// The window's size, as a Chromium popup asks (`width=400,height=300`).
const START: (i32, i32) = (400, 300);
/// The client-side shadow (and resize border) around the window
/// geometry, as Chromium draws it.
const SHADOW: i32 = 16;
/// The height of the title bar the client draws inside its geometry.
const TITLE_H: i32 = 32;

#[derive(Default)]
struct State {
    /// The surface under the pointer and where on it (surface-local).
    pointer: Option<(wl_surface::WlSurface, f64, f64)>,
    /// The serial of the last button press.
    press: Option<u32>,
    /// The last toplevel configure: size and whether resizing.
    configure: Option<((i32, i32), bool)>,
    /// A configure to ack.
    pending: Option<u32>,
}

macro_rules! quiet {
    ($($iface:ty),*) => {$(
        impl Dispatch<$iface, ()> for State {
            fn event(_: &mut Self, _: &$iface, _: <$iface as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
        }
    )*};
}
quiet!(wl_compositor::WlCompositor, wl_surface::WlSurface, wl_shm::WlShm, wl_shm_pool::WlShmPool, wl_buffer::WlBuffer, wl_seat::WlSeat);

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
impl Dispatch<xdg_toplevel::XdgToplevel, ()> for State {
    fn event(state: &mut Self, _: &xdg_toplevel::XdgToplevel, event: xdg_toplevel::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_toplevel::Event::Configure { width, height, states } = event {
            let resizing = xdg_toplevel::State::Resizing as u32;
            let r = states.as_chunks::<4>().0.iter().any(|c| u32::from_ne_bytes(*c) == resizing);
            state.configure = Some(((width, height), r));
        }
    }
}
impl Dispatch<xdg_surface::XdgSurface, ()> for State {
    fn event(state: &mut Self, _: &xdg_surface::XdgSurface, event: xdg_surface::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_surface::Event::Configure { serial } = event {
            state.pending = Some(serial);
        }
    }
}
impl Dispatch<wl_pointer::WlPointer, ()> for State {
    fn event(state: &mut Self, _: &wl_pointer::WlPointer, event: wl_pointer::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match event {
            wl_pointer::Event::Enter { surface, surface_x, surface_y, .. } => state.pointer = Some((surface, surface_x, surface_y)),
            wl_pointer::Event::Leave { .. } => state.pointer = None,
            wl_pointer::Event::Motion { surface_x, surface_y, .. } => {
                if let Some(p) = state.pointer.as_mut() {
                    (p.1, p.2) = (surface_x, surface_y);
                }
            }
            wl_pointer::Event::Button { serial, state: wayland_client::WEnum::Value(wl_pointer::ButtonState::Pressed), .. } => state.press = Some(serial),
            _ => {}
        }
    }
}

fn session() -> Option<HeadlessSession> {
    let comp = std::path::PathBuf::from(env!("CARGO_BIN_EXE_helix-comp"));
    HeadlessSession::start(Options {
        comp: &comp,
        shell: None,
        size: (SIZE.0 as u32, SIZE.1 as u32),
        // No edge tiling: nothing here goes near an edge, but be sure.
        settings: "[org/gnome/mutter]\nedge-tiling=false\n",
        env: vec![],
    })
}

fn tail(session: &HeadlessSession) -> String {
    let log = session.log();
    log.lines().rev().take(40).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n")
}

/// The interfaces the compositor offers an ordinary app.
fn interfaces(session: &HeadlessSession) -> Vec<String> {
    let conn = Connection::from_socket(UnixStream::connect(&session.wayland_display).unwrap()).unwrap();
    let (globals, _queue) = registry_queue_init::<State>(&conn).unwrap();
    globals.contents().clone_list().into_iter().map(|g| g.interface).collect()
}

#[test]
fn the_decoration_manager_is_not_offered() {
    let Some(session) = session() else { return };
    let offered = interfaces(&session);
    // The registry was read: the shell is there.
    assert!(offered.iter().any(|i| i == "xdg_wm_base"), "no xdg_wm_base among {offered:?}");
    assert!(
        !offered.iter().any(|i| i == "zxdg_decoration_manager_v1"),
        "zxdg_decoration_manager_v1 is offered, but Helix draws no frames for Wayland windows: {offered:?}"
    );
}

struct Client {
    queue: EventQueue<State>,
    qh: QueueHandle<State>,
    state: State,
    compositor: wl_compositor::WlCompositor,
    shm: wl_shm::WlShm,
    base: xdg_wm_base::XdgWmBase,
    seat: wl_seat::WlSeat,
}

/// A window that draws its own frame: a title bar at the top of its
/// window geometry, and a shadow (its resize border) around it.
struct Toplevel {
    surface: wl_surface::WlSurface,
    xdg: xdg_surface::XdgSurface,
    toplevel: xdg_toplevel::XdgToplevel,
    size: (i32, i32),
}

/// The frame drawn at `(w, h)` (window geometry): a transparent shadow, a
/// dark title bar and a light body.
fn buffer(shm: &wl_shm::WlShm, qh: &QueueHandle<State>, (w, h): (i32, i32)) -> wl_buffer::WlBuffer {
    let full = (w + 2 * SHADOW, h + 2 * SHADOW);
    let mut bytes = Vec::with_capacity((full.0 * full.1 * 4) as usize);
    for y in 0..full.1 {
        for x in 0..full.0 {
            let (gx, gy) = (x - SHADOW, y - SHADOW);
            let pixel: u32 = if gx < 0 || gy < 0 || gx >= w || gy >= h {
                0x2000_0000
            } else if gy < TITLE_H {
                0xFF30_3030
            } else {
                0xFFF0_F0F0
            };
            bytes.extend_from_slice(&pixel.to_le_bytes());
        }
    }
    // SAFETY: memfd_create returns a new fd we own (or -1).
    let raw = unsafe { libc::memfd_create(c"deco-test".as_ptr(), libc::MFD_CLOEXEC) };
    assert!(raw >= 0);
    // SAFETY: just created.
    let fd = unsafe { <std::os::fd::OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(raw) };
    std::io::Write::write_all(&mut std::fs::File::from(fd.try_clone().unwrap()), &bytes).unwrap();
    let pool = shm.create_pool(fd.as_fd(), bytes.len() as i32, qh, ());
    let buffer = pool.create_buffer(0, full.0, full.1, full.0 * 4, wl_shm::Format::Argb8888, qh, ());
    pool.destroy();
    buffer
}

impl Client {
    fn connect(session: &HeadlessSession) -> Self {
        let conn = Connection::from_socket(UnixStream::connect(&session.wayland_display).unwrap()).unwrap();
        let (globals, queue) = registry_queue_init::<State>(&conn).unwrap();
        let qh = queue.handle();
        // As Chromium: server-side decorations only when the compositor
        // offers them; otherwise its own frame.
        let offered = globals.contents().with_list(|l| l.iter().any(|g| g.interface == "zxdg_decoration_manager_v1"));
        assert!(!offered, "the decoration manager is offered: Chromium would draw no frame");
        let seat: wl_seat::WlSeat = globals.bind(&qh, 5..=9, ()).unwrap();
        seat.get_pointer(&qh, ());
        Client {
            compositor: globals.bind(&qh, 4..=6, ()).unwrap(),
            shm: globals.bind(&qh, 1..=1, ()).unwrap(),
            base: globals.bind(&qh, 1..=6, ()).unwrap(),
            seat,
            queue,
            qh,
            state: State::default(),
        }
    }

    /// Handle events, answering a configure by drawing at its size.
    fn settle(&mut self, t: &mut Toplevel) {
        for _ in 0..3 {
            self.queue.roundtrip(&mut self.state).unwrap();
            let Some(serial) = self.state.pending.take() else { continue };
            t.xdg.ack_configure(serial);
            if let Some(((w, h), _)) = self.state.configure {
                if w > 0 && h > 0 {
                    t.size = (w, h);
                }
            }
            t.xdg.set_window_geometry(SHADOW, SHADOW, t.size.0, t.size.1);
            t.surface.attach(Some(&buffer(&self.shm, &self.qh, t.size)), 0, 0);
            t.surface.damage_buffer(0, 0, t.size.0 + 2 * SHADOW, t.size.1 + 2 * SHADOW);
            t.surface.commit();
        }
    }

    fn toplevel(&mut self) -> Toplevel {
        let surface = self.compositor.create_surface(&self.qh, ());
        let xdg = self.base.get_xdg_surface(&surface, &self.qh, ());
        let toplevel = xdg.get_toplevel(&self.qh, ());
        toplevel.set_title("popup player".into());
        surface.commit();
        let mut t = Toplevel { surface, xdg, toplevel, size: START };
        self.state.configure = None;
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.state.configure.is_none() {
            assert!(Instant::now() < deadline, "no first configure");
            self.settle(&mut t);
        }
        self.settle(&mut t);
        t
    }

    /// Where `t`'s window geometry is on the screen, found with the
    /// pointer at `(x, y)` (which must be over it).
    fn origin_at(&mut self, session: &mut HeadlessSession, t: &mut Toplevel, (x, y): (i32, i32)) -> (i32, i32) {
        // A motion off and back makes sure the client hears where it is.
        session.input(&format!("move {} {y}", x + 1));
        session.input(&format!("move {x} {y}"));
        self.settle(t);
        match self.state.pointer.clone() {
            Some((surface, sx, sy)) if surface == t.surface => (x - (sx as i32 - SHADOW), y - (sy as i32 - SHADOW)),
            other => panic!("the pointer at {x},{y} is not on the window: {other:?}\n{}", tail(session)),
        }
    }

    /// Press the button at `(x, y)`: the serial of the press the app got.
    fn press(&mut self, session: &mut HeadlessSession, t: &mut Toplevel, (x, y): (i32, i32)) -> u32 {
        session.input(&format!("move {x} {y}"));
        self.settle(t);
        assert!(self.state.pointer.as_ref().is_some_and(|(s, ..)| s == &t.surface), "the pointer at {x},{y} is not on the window");
        self.state.press = None;
        session.input("button 272 1");
        self.settle(t);
        self.state.press.unwrap_or_else(|| panic!("the press at {x},{y} did not reach the app\n{}", tail(session)))
    }

    /// Drag the pressed pointer from `from` by `by` in ten steps, then
    /// release it.
    fn drag(&mut self, session: &mut HeadlessSession, t: &mut Toplevel, from: (i32, i32), by: (i32, i32)) {
        for step in 1..=10 {
            session.input(&format!("move {} {}", from.0 + step * by.0 / 10, from.1 + step * by.1 / 10));
            self.settle(t);
        }
        session.input("button 272 0");
        self.settle(t);
        self.settle(t);
    }
}

/// A Chromium-style popup without the decoration manager draws its own
/// title bar and resize border, and Helix honours the `move` and
/// `resize` it sends from a press on them.
#[test]
fn a_self_framed_window_moves_and_resizes_from_its_own_frame() {
    let Some(mut session) = session() else { return };
    let mut c = Client::connect(&session);
    let mut t = c.toplevel();
    assert_eq!(t.size, START, "the window has the size it drew");
    // New windows are centered on the (only) monitor.
    let origin = c.origin_at(&mut session, &mut t, (SIZE.0 / 2, SIZE.1 / 2));

    // Its own title bar: it asks to move.
    let at = (origin.0 + 150, origin.1 + TITLE_H / 2);
    let serial = c.press(&mut session, &mut t, at);
    t.toplevel._move(&c.seat, serial);
    c.settle(&mut t);
    let by = (-120, 90);
    c.drag(&mut session, &mut t, at, by);
    let moved = c.origin_at(&mut session, &mut t, (at.0 + by.0, at.1 + by.1 + 60));
    assert_eq!(moved, (origin.0 + by.0, origin.1 + by.1), "the window followed its title bar (from {origin:?})\n{}", tail(&session));
    assert_eq!(t.size, START, "moving did not resize it");

    // Its own resize border, in the shadow right of its geometry: it asks
    // to resize by the right edge.
    let at = (moved.0 + START.0 + SHADOW / 2, moved.1 + 150);
    let serial = c.press(&mut session, &mut t, at);
    t.toplevel.resize(&c.seat, serial, xdg_toplevel::ResizeEdge::Right);
    c.settle(&mut t);
    assert!(c.state.configure.is_some_and(|(_, r)| r), "resizing: {:?}", c.state.configure);
    c.drag(&mut session, &mut t, at, (60, 0));
    assert_eq!(t.size, (START.0 + 60, START.1), "the right edge followed the pointer\n{}", tail(&session));
    assert!(c.state.configure.is_some_and(|(_, r)| !r), "no longer resizing once released: {:?}", c.state.configure);
    let o = c.origin_at(&mut session, &mut t, (moved.0 + 100, moved.1 + 100));
    assert_eq!(o, moved, "the left edge stayed");
}
