//! Screenshots the Hyprshot way (helixdesktop/desktop#313,
//! helixdesktop/apps#217), end to end: a headless Helix session
//! (helix-comp with helix-shell, scratch home, private bus) with a client
//! window of this test (left half red, right half blue) that watches the
//! clipboard. The test calls `org.helixdesktop.Screenshot.Capture` as the
//! Screenshot app does (owning `org.gnome.Screenshot`), or presses Print,
//! and answers the picker with the test input.
//!
//! - Each mode (region, window, output, active window and output): the
//!   saved PNG has the size and the pixels of what was picked, and the
//!   clipboard offers it as `image/png`.
//! - Freeze: the window changing while the user picks is not in the image.
//! - Cancelling (Escape, right click, Close) at each step leaves no file,
//!   the clipboard as it was and no notification.
//! - The overlay with the keyboard only: Print, mode keys, arrows, Tab to
//!   Capture, the timer menu, Enter.
//! - A delay: the countdown is shown but not in the image, and the screen
//!   freezes when it ends.
//! - Annotate Before Saving (with a stand-in annotator installed): A in
//!   the overlay, then the screenshot is saved and opened in the
//!   annotator, not copied or announced.
//!
//! Needs helix-comp built next to this test; skipped otherwise.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use helix_test_support::headless::{sibling_binary, HeadlessSession, Options};
use smithay_client_toolkit::reexports::client::globals::{registry_queue_init, GlobalListContents};
use smithay_client_toolkit::reexports::client::protocol::{
    wl_buffer, wl_callback, wl_compositor, wl_data_device, wl_data_device_manager, wl_data_offer, wl_data_source, wl_keyboard, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool, wl_surface,
};
use smithay_client_toolkit::reexports::client::{event_created_child, Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use smithay_client_toolkit::reexports::protocols::xdg::shell::client::{xdg_surface, xdg_toplevel, xdg_wm_base};
use zbus::zvariant::{OwnedValue, Value};

const SIZE: (u32, u32) = (1280, 720);
const PATH: &str = "/org/gnome/Shell/Screenshot";
const IFACE: &str = "org.helixdesktop.Screenshot";
const PNG: &str = "image/png";
const TEXT: &str = "text/plain;charset=utf-8";
const RED: [u8; 3] = [255, 0, 0];
const BLUE: [u8; 3] = [0, 0, 255];
const GREEN: [u8; 3] = [0, 255, 0];
const YELLOW: [u8; 3] = [255, 255, 0];
/// The client window's size.
const WIN: (i32, i32) = (600, 400);

// ----- The client window -----------------------------------------------------

#[derive(Default)]
struct OfferData(Mutex<Vec<String>>);

#[derive(Default)]
struct Client {
    configure: Option<u32>,
    shown: bool,
    focused: bool,
    serial: Option<u32>,
    selection: Option<(wl_data_offer::WlDataOffer, Vec<String>)>,
    /// The client's own clipboard was taken over.
    lost_clipboard: bool,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Client {
    fn event(_: &mut Self, _: &wl_registry::WlRegistry, _: wl_registry::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}

macro_rules! quiet {
    ($($iface:ty),*) => {$(
        impl Dispatch<$iface, ()> for Client {
            fn event(_: &mut Self, _: &$iface, _: <$iface as smithay_client_toolkit::reexports::client::Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
        }
    )*};
}
quiet!(wl_compositor::WlCompositor, wl_surface::WlSurface, wl_shm::WlShm, wl_shm_pool::WlShmPool, wl_buffer::WlBuffer, wl_seat::WlSeat, wl_data_device_manager::WlDataDeviceManager, xdg_toplevel::XdgToplevel);

impl Dispatch<wl_callback::WlCallback, ()> for Client {
    fn event(state: &mut Self, _: &wl_callback::WlCallback, event: wl_callback::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_callback::Event::Done { .. } = event {
            state.shown = true;
        }
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for Client {
    fn event(_: &mut Self, base: &xdg_wm_base::XdgWmBase, event: xdg_wm_base::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            base.pong(serial);
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, ()> for Client {
    fn event(state: &mut Self, _: &xdg_surface::XdgSurface, event: xdg_surface::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let xdg_surface::Event::Configure { serial } = event {
            state.configure = Some(serial);
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for Client {
    fn event(state: &mut Self, _: &wl_pointer::WlPointer, event: wl_pointer::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_pointer::Event::Button { serial, .. } = event {
            state.serial = Some(serial);
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for Client {
    fn event(state: &mut Self, _: &wl_keyboard::WlKeyboard, event: wl_keyboard::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match event {
            wl_keyboard::Event::Enter { .. } => state.focused = true,
            wl_keyboard::Event::Leave { .. } => state.focused = false,
            _ => {}
        }
    }
}

impl Dispatch<wl_data_device::WlDataDevice, ()> for Client {
    fn event(state: &mut Self, _: &wl_data_device::WlDataDevice, event: wl_data_device::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_data_device::Event::Selection { id } = event {
            state.selection = id.map(|offer| {
                let types = offer.data::<OfferData>().map(|d| d.0.lock().unwrap().clone()).unwrap_or_default();
                (offer, types)
            });
        }
    }
    event_created_child!(Client, wl_data_device::WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (wl_data_offer::WlDataOffer, OfferData::default()),
    ]);
}

impl Dispatch<wl_data_offer::WlDataOffer, OfferData> for Client {
    fn event(_: &mut Self, _: &wl_data_offer::WlDataOffer, event: wl_data_offer::Event, data: &OfferData, _: &Connection, _: &QueueHandle<Self>) {
        if let wl_data_offer::Event::Offer { mime_type } = event {
            data.0.lock().unwrap().push(mime_type);
        }
    }
}

impl Dispatch<wl_data_source::WlDataSource, ()> for Client {
    fn event(state: &mut Self, _: &wl_data_source::WlDataSource, event: wl_data_source::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match event {
            wl_data_source::Event::Send { fd, .. } => {
                let _ = std::fs::File::from(fd).write_all(b"the client's words");
            }
            wl_data_source::Event::Cancelled => state.lost_clipboard = true,
            _ => {}
        }
    }
}

/// The test's window: `WIN` big, its left half one color and its right
/// half another; it can repaint and own or read the clipboard.
struct App {
    queue: EventQueue<Client>,
    state: Client,
    qh: QueueHandle<Client>,
    shm: wl_shm::WlShm,
    surface: wl_surface::WlSurface,
    device: wl_data_device::WlDataDevice,
    devices: wl_data_device_manager::WlDataDeviceManager,
    _conn: Connection,
}

impl App {
    fn open(session: &HeadlessSession, left: [u8; 3], right: [u8; 3]) -> App {
        let stream = std::os::unix::net::UnixStream::connect(&session.wayland_display).unwrap();
        let conn = Connection::from_socket(stream).unwrap();
        let (globals, queue) = registry_queue_init::<Client>(&conn).unwrap();
        let qh = queue.handle();
        let compositor: wl_compositor::WlCompositor = globals.bind(&qh, 1..=5, ()).unwrap();
        let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ()).unwrap();
        let base: xdg_wm_base::XdgWmBase = globals.bind(&qh, 1..=5, ()).unwrap();
        let seat: wl_seat::WlSeat = globals.bind(&qh, 1..=7, ()).unwrap();
        let devices: wl_data_device_manager::WlDataDeviceManager = globals.bind(&qh, 1..=3, ()).unwrap();
        let _pointer = seat.get_pointer(&qh, ());
        let _keyboard = seat.get_keyboard(&qh, ());
        let device = devices.get_data_device(&seat, &qh, ());
        let surface = compositor.create_surface(&qh, ());
        let xdg = base.get_xdg_surface(&surface, &qh, ());
        let toplevel = xdg.get_toplevel(&qh, ());
        toplevel.set_app_id("org.example.ShotTest".into());
        toplevel.set_title("Shot test".into());
        surface.commit();
        let mut app = App { queue, state: Client::default(), qh, shm, surface, device, devices, _conn: conn };
        app.until("the first configure", |c| c.configure.is_some());
        xdg.ack_configure(app.state.configure.take().unwrap());
        app.paint(left, right);
        app.until("the window is shown", |c| c.shown);
        app.until("the window has the keyboard", |c| c.focused);
        // Kept alive with the surface.
        std::mem::forget((xdg, toplevel, _pointer, _keyboard));
        app
    }

    /// Show the halves in these colors.
    fn paint(&mut self, left: [u8; 3], right: [u8; 3]) {
        let (w, h) = WIN;
        let px = |c: [u8; 3]| [c[2], c[1], c[0], 0xFF];
        let mut bytes = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..h {
            for x in 0..w {
                bytes.extend_from_slice(&px(if x < w / 2 { left } else { right }));
            }
        }
        // SAFETY: memfd_create returns a new fd we own (or -1).
        let raw = unsafe { libc::memfd_create(c"shot-test".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(raw >= 0);
        // SAFETY: just created.
        let fd = unsafe { <OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(raw) };
        std::fs::File::from(fd.try_clone().unwrap()).write_all(&bytes).unwrap();
        let pool = self.shm.create_pool(fd.as_fd(), bytes.len() as i32, &self.qh, ());
        let buffer = pool.create_buffer(0, w, h, w * 4, wl_shm::Format::Argb8888, &self.qh, ());
        pool.destroy();
        self.state.shown = false;
        self.surface.attach(Some(&buffer), 0, 0);
        self.surface.damage(0, 0, w, h);
        self.surface.frame(&self.qh, ());
        self.surface.commit();
        self.pump(20);
    }

    fn pump(&mut self, ms: u64) {
        self.queue.dispatch_pending(&mut self.state).unwrap();
        self.queue.flush().unwrap();
        if let Some(guard) = self.queue.prepare_read() {
            let mut fds = [libc::pollfd { fd: guard.connection_fd().as_raw_fd(), events: libc::POLLIN, revents: 0 }];
            // SAFETY: one valid pollfd.
            let ready = unsafe { libc::poll(fds.as_mut_ptr(), 1, ms as i32) };
            if ready > 0 {
                let _ = guard.read();
            }
        }
        self.queue.dispatch_pending(&mut self.state).unwrap();
        self.queue.flush().unwrap();
    }

    fn pump_for(&mut self, ms: u64) {
        let until = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < until {
            self.pump(20);
        }
    }

    fn until(&mut self, what: &str, done: impl Fn(&Client) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !done(&self.state) {
            assert!(Instant::now() < deadline, "timed out: {what}");
            self.pump(50);
        }
    }

    /// Own the clipboard (text), with the serial of a click on the window
    /// at `at`.
    fn own_clipboard(&mut self, session: &mut HeadlessSession, at: (i32, i32)) {
        self.state.serial = None;
        session.input(&format!("click {} {}", at.0, at.1));
        self.until("a button serial", |c| c.serial.is_some());
        let source = self.devices.create_data_source(&self.qh, ());
        source.offer(TEXT.into());
        self.device.set_selection(Some(&source), self.state.serial.unwrap());
        self.until("the client's own selection", |c| c.selection.as_ref().is_some_and(|(_, t)| t.iter().any(|t| t == TEXT)));
        std::mem::forget(source);
    }

    /// Wait for the clipboard to offer a PNG image, and read it.
    fn clipboard_png(&mut self) -> Vec<u8> {
        self.until("the window has the keyboard again", |c| c.focused);
        self.until("an image on the clipboard", |c| c.selection.as_ref().is_some_and(|(_, t)| t.iter().any(|t| t == PNG)));
        let (offer, _) = self.state.selection.clone().unwrap();
        let (read, write) = std::io::pipe().unwrap();
        offer.receive(PNG.into(), write.as_fd());
        drop(write);
        self.queue.flush().unwrap();
        let reader = std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let mut read = read;
            let _ = read.read_to_end(&mut bytes);
            bytes
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        while !reader.is_finished() {
            assert!(Instant::now() < deadline, "the clipboard was never read");
            self.pump(20);
        }
        reader.join().unwrap()
    }
}

// ----- The session -------------------------------------------------------------

struct Shot {
    session: HeadlessSession,
    rt: tokio::runtime::Runtime,
    /// The Screenshot app's connection (owns `org.gnome.Screenshot`).
    app: zbus::Connection,
}

type Reply = tokio::task::JoinHandle<zbus::Result<HashMap<String, OwnedValue>>>;

impl Shot {
    /// A session with `outputs` monitors side by side, or `None` (skipped).
    /// No annotator is installed (one on the host is hidden).
    fn start(outputs: usize) -> Option<Shot> {
        Self::start_with(outputs, false)
    }

    /// [`Shot::start`], with a stand-in annotator installed when
    /// `annotator`: it writes the file it is given into `annotated` in the
    /// session's home.
    fn start_with(outputs: usize, annotator: bool) -> Option<Shot> {
        let Some(comp) = sibling_binary("helix-comp") else {
            eprintln!("helix-comp is not built next to this test; skipped");
            return None;
        };
        let shell = PathBuf::from(env!("CARGO_BIN_EXE_helix-shell"));
        let settings = "[org/gnome/desktop/interface]\nenable-hot-corners=false\nenable-animations=false\n";
        let env = vec![
            // HELIX_SHOT_LOG adds to the log (directives for RUST_LOG).
            ("RUST_LOG".to_owned(), format!("info,helix_shell::ui::capture=debug,helix_shell::screenshot=debug,{}", std::env::var("HELIX_SHOT_LOG").unwrap_or_default())),
            ("HELIX_HEADLESS_OUTPUTS".to_owned(), outputs.to_string()),
        ];
        let session = HeadlessSession::start_prepared(Options { comp: &comp, shell: Some(&shell), size: SIZE, settings, env }, |home| {
            std::fs::create_dir_all(home.join("Pictures")).unwrap();
            std::fs::write(home.join(".config/user-dirs.dirs"), "XDG_PICTURES_DIR=\"$HOME/Pictures\"\n").unwrap();
            // The user's applications come first: the stand-in, or the
            // annotator hidden.
            let apps = home.join(".local/share/applications");
            std::fs::create_dir_all(&apps).unwrap();
            let entry = if annotator {
                let script = home.join("annotator.sh");
                std::fs::write(&script, format!("#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{}'\n", home.join("annotated").display())).unwrap();
                std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
                format!("[Desktop Entry]\nType=Application\nName=Annotate\nExec={} %f\nMimeType=image/png;\n", script.display())
            } else {
                "[Desktop Entry]\nType=Application\nName=Annotate\nExec=false\nHidden=true\n".to_owned()
            };
            std::fs::write(apps.join("org.helixdesktop.Screenshot.Annotator.desktop"), entry).unwrap();
        })?;
        assert!(session.wait_for_log("namespace=\"helix-panel\"", Duration::from_secs(30)), "the shell's panel:\n{}", session.log());
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let app = rt.block_on(async {
            let conn = session.bus().connect().await;
            conn.request_name("org.gnome.Screenshot").await.expect("the app's name");
            conn
        });
        Some(Shot { session, rt, app })
    }

    /// Call `Capture` with `options` (it answers when the user is done).
    fn capture(&self, options: &[(&str, Value<'static>)]) -> Reply {
        let options: HashMap<String, OwnedValue> = options.iter().map(|(k, v)| ((*k).to_owned(), OwnedValue::try_from(v.clone()).unwrap())).collect();
        let conn = self.app.clone();
        self.rt.spawn(async move {
            let reply = conn.call_method(Some("org.gnome.Shell"), PATH, Some(IFACE), "Capture", &(options,)).await?;
            reply.body().deserialize::<HashMap<String, OwnedValue>>()
        })
    }

    /// Wait for `Capture`'s answer, pumping the window meanwhile.
    fn answer(&self, app: &mut App, reply: Reply) -> zbus::Result<HashMap<String, OwnedValue>> {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !reply.is_finished() {
            assert!(Instant::now() < deadline, "Capture never answered:\n{}", self.session.log());
            app.pump(20);
        }
        self.rt.block_on(reply).unwrap()
    }

    /// Wait until the picker has opened `n` times (and is drawn).
    fn picker_open(&self, n: usize) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while self.session.log().matches("picker open").count() < n {
            assert!(Instant::now() < deadline, "the picker did not open:\n{}", self.session.log());
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_millis(600));
    }

    /// The screenshots saved so far.
    fn saved(&self) -> Vec<PathBuf> {
        let dir = self.session.home().join("Pictures/Screenshots");
        let mut files: Vec<PathBuf> = std::fs::read_dir(&dir).map(|d| d.flatten().map(|e| e.path()).collect()).unwrap_or_default();
        files.sort();
        files
    }

    /// Notification banners shown so far.
    fn banners(&self) -> usize {
        self.session.log().matches("namespace=\"helix-notification\"").count()
    }
}

/// An RGBA image.
struct Image {
    w: u32,
    h: u32,
    rgba: Vec<u8>,
}

impl Image {
    fn read(bytes: &[u8]) -> Image {
        let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
        decoder.set_transformations(png::Transformations::EXPAND);
        let mut reader = decoder.read_info().expect("a PNG image");
        let mut buf = vec![0; reader.output_buffer_size()];
        let info = reader.next_frame(&mut buf).unwrap();
        let n = info.color_type.samples();
        let rgba = buf[..info.buffer_size()].chunks(n).flat_map(|p| [p[0], p[1], p[2], if n == 4 { p[3] } else { 255 }]).collect();
        Image { w: info.width, h: info.height, rgba }
    }

    fn from_snapshot((w, h, rgba): (u32, u32, Vec<u8>)) -> Image {
        Image { w, h, rgba }
    }

    fn at(&self, x: u32, y: u32) -> [u8; 3] {
        let i = ((y * self.w + x) * 4) as usize;
        [self.rgba[i], self.rgba[i + 1], self.rgba[i + 2]]
    }

    /// Where `color` is: its bounding box (x, y, w, h).
    fn find(&self, color: [u8; 3]) -> Option<(i32, i32, i32, i32)> {
        let (mut x0, mut y0, mut x1, mut y1) = (u32::MAX, u32::MAX, 0, 0);
        for y in 0..self.h {
            for x in 0..self.w {
                if self.at(x, y) == color {
                    (x0, y0, x1, y1) = (x0.min(x), y0.min(y), x1.max(x), y1.max(y));
                }
            }
        }
        (x0 != u32::MAX).then(|| (x0 as i32, y0 as i32, (x1 - x0 + 1) as i32, (y1 - y0 + 1) as i32))
    }

    /// How many pixels have `color`.
    fn count(&self, color: [u8; 3]) -> usize {
        self.rgba.chunks(4).filter(|p| p[..3] == color).count()
    }
}

/// The client window's place: the top left of its part in `left` (`width`
/// wide), from the compositor's snapshot.
fn window_place(session: &HeadlessSession, left: [u8; 3], width: i32) -> (i32, i32) {
    let snapshot = Image::from_snapshot(session.fresh_snapshot());
    let (x, y, w, h) = snapshot.find(left).expect("the window on screen");
    assert_eq!((w, h), (width, WIN.1), "the whole window is on screen");
    (x, y)
}

fn area(result: &HashMap<String, OwnedValue>) -> (i32, i32, i32, i32) {
    result["area"].try_clone().unwrap().try_into().unwrap()
}

fn saved_path(result: &HashMap<String, OwnedValue>) -> PathBuf {
    let path: String = result["path"].try_clone().unwrap().try_into().unwrap();
    PathBuf::from(path)
}

/// The saved file is the image on the clipboard; its pixels.
fn saved_and_copied(app: &mut App, path: &Path) -> Image {
    let bytes = std::fs::read(path).expect("the screenshot saved");
    assert!(path.extension().is_some_and(|e| e == "png"), "{}", path.display());
    let copied = app.clipboard_png();
    assert!(copied == bytes, "the clipboard holds the saved image ({} and {} bytes)", copied.len(), bytes.len());
    Image::read(&bytes)
}

fn error_message(err: zbus::Error) -> String {
    match err {
        zbus::Error::MethodError(name, Some(message), _) => format!("{name}: {message}"),
        other => other.to_string(),
    }
}

// ----- Modes -----------------------------------------------------------------

/// Region: a drag across the window's halves is taken when it ends.
#[test]
fn region() {
    let Some(mut shot) = Shot::start(1) else { return };
    let mut app = App::open(&shot.session, RED, BLUE);
    let (wx, wy) = window_place(&shot.session, RED, WIN.0 / 2);
    let banners = shot.banners();
    let reply = shot.capture(&[("mode", Value::from("region"))]);
    shot.picker_open(1);
    // From 100 px into the red half to 60 px into the blue half.
    let (x0, y0) = (wx + 200, wy + 50);
    let (x1, y1) = (wx + WIN.0 / 2 + 60, wy + 250);
    shot.session.input(&format!("move {x0} {y0}\nbutton 272 1\nmove {} {}\nmove {x1} {y1}\nbutton 272 0", x0 + 30, y0 + 30));
    let result = shot.answer(&mut app, reply).expect("a region");
    assert_eq!(area(&result), (x0, y0, x1 - x0, y1 - y0));
    let path = saved_path(&result);
    assert!(path.starts_with(shot.session.home().join("Pictures/Screenshots")), "{}", path.display());
    let image = saved_and_copied(&mut app, &path);
    assert_eq!((image.w, image.h), ((x1 - x0) as u32, (y1 - y0) as u32));
    let split = (wx + WIN.0 / 2 - x0) as u32;
    assert_eq!(image.at(0, 0), RED);
    assert_eq!(image.at(split - 1, image.h - 1), RED);
    assert_eq!(image.at(split, 0), BLUE);
    assert_eq!(image.at(image.w - 1, image.h - 1), BLUE);
    assert!(shot.session.wait_for_log("new layer surface namespace=\"helix-notification\"", Duration::from_secs(10)) && shot.banners() > banners, "announced");
}

/// Window: hovering highlights, a click takes the window (its pixels
/// only, from the frozen screen).
#[test]
fn window() {
    let Some(mut shot) = Shot::start(1) else { return };
    let mut app = App::open(&shot.session, RED, BLUE);
    let (wx, wy) = window_place(&shot.session, RED, WIN.0 / 2);
    let reply = shot.capture(&[("mode", Value::from("window"))]);
    shot.picker_open(1);
    shot.session.input(&format!("move {} {}", wx + 10, wy + 10));
    std::thread::sleep(Duration::from_millis(300));
    // The hovered window is lit: its pixels show undimmed through the
    // picker, the rest of the screen is dimmed.
    let during = Image::from_snapshot(shot.session.fresh_snapshot());
    assert_eq!(during.at((wx + 20) as u32, (wy + 20) as u32), RED, "the window under the pointer is lit");
    shot.session.input(&format!("click {} {}", wx + 10, wy + 10));
    let result = shot.answer(&mut app, reply).expect("a window");
    assert_eq!(area(&result), (wx, wy, WIN.0, WIN.1));
    let image = saved_and_copied(&mut app, &saved_path(&result));
    assert_eq!((image.w, image.h), (WIN.0 as u32, WIN.1 as u32));
    assert_eq!(image.count(RED) + image.count(BLUE), (WIN.0 * WIN.1) as usize, "only the window");
}

/// Output: on two monitors, hovering the second lights it, a click takes
/// all of it.
#[test]
fn output() {
    let Some(mut shot) = Shot::start(2) else { return };
    let mut app = App::open(&shot.session, RED, BLUE);
    let reply = shot.capture(&[("mode", Value::from("output"))]);
    shot.picker_open(1);
    let second = (SIZE.0 as i32 + 300, 300);
    shot.session.input(&format!("move {} {}", second.0, second.1));
    std::thread::sleep(Duration::from_millis(300));
    shot.session.input(&format!("click {} {}", second.0, second.1));
    let result = shot.answer(&mut app, reply).expect("a monitor");
    assert_eq!(area(&result), (SIZE.0 as i32, 0, SIZE.0 as i32, SIZE.1 as i32));
    let image = saved_and_copied(&mut app, &saved_path(&result));
    assert_eq!((image.w, image.h), SIZE);
    assert_eq!(image.count(RED), 0, "not the first monitor, where the window is");
}

/// Active: the focused window and the monitor under the pointer, with no
/// picking.
#[test]
fn active() {
    let Some(mut shot) = Shot::start(2) else { return };
    let mut app = App::open(&shot.session, RED, BLUE);
    let (wx, wy) = window_place(&shot.session, RED, WIN.0 / 2);
    let reply = shot.capture(&[("mode", Value::from("window")), ("active", Value::from(true))]);
    let result = shot.answer(&mut app, reply).expect("the focused window");
    assert!(!shot.session.log().contains("picker open"), "nothing to pick");
    assert_eq!(area(&result), (wx, wy, WIN.0, WIN.1));
    let image = saved_and_copied(&mut app, &saved_path(&result));
    assert_eq!((image.w, image.h), (WIN.0 as u32, WIN.1 as u32));
    assert_eq!(image.at(0, 0), RED);
    assert_eq!(image.at(image.w - 1, 0), BLUE);

    // The pointer on the second monitor: that one.
    shot.session.input(&format!("move {} 200", SIZE.0 + 200));
    app.state.selection = None;
    let reply = shot.capture(&[("mode", Value::from("output")), ("active", Value::from(true))]);
    let result = shot.answer(&mut app, reply).expect("the monitor under the pointer");
    assert_eq!(area(&result), (SIZE.0 as i32, 0, SIZE.0 as i32, SIZE.1 as i32));
    let image = saved_and_copied(&mut app, &saved_path(&result));
    assert_eq!((image.w, image.h), SIZE);
}

// ----- Freeze, cancelling, the overlay, the delay ---------------------------------

/// The window turns green while the user picks: the image is what the
/// screen showed when the picker opened.
#[test]
fn freeze() {
    let Some(mut shot) = Shot::start(1) else { return };
    let mut app = App::open(&shot.session, RED, BLUE);
    let (wx, wy) = window_place(&shot.session, RED, WIN.0 / 2);
    let reply = shot.capture(&[("mode", Value::from("region"))]);
    shot.picker_open(1);
    app.paint(GREEN, GREEN);
    app.until("the green frame shown", |c| c.shown);
    app.pump_for(300);
    let (x0, y0, x1, y1) = (wx + 10, wy + 10, wx + WIN.0 - 10, wy + WIN.1 - 10);
    shot.session.input(&format!("move {x0} {y0}\nbutton 272 1\nmove {x1} {y1}\nbutton 272 0"));
    let result = shot.answer(&mut app, reply).expect("a region");
    let image = saved_and_copied(&mut app, &saved_path(&result));
    assert_eq!(image.count(GREEN), 0, "nothing of what changed after the freeze");
    assert_eq!(image.at(0, 0), RED);
    assert_eq!(image.at(image.w - 1, 0), BLUE);

    // Without the freeze the region is taken live.
    let reply = shot.capture(&[("mode", Value::from("region")), ("freeze", Value::from(false))]);
    shot.picker_open(2);
    app.paint(YELLOW, YELLOW);
    app.until("the yellow frame shown", |c| c.shown);
    app.pump_for(300);
    shot.session.input(&format!("move {x0} {y0}\nbutton 272 1\nmove {x1} {y1}\nbutton 272 0"));
    let result = shot.answer(&mut app, reply).expect("a region");
    let image = Image::read(&std::fs::read(saved_path(&result)).unwrap());
    assert_eq!(image.at(0, 0), YELLOW, "--no-freeze: what is shown when the pick ends");
}

/// Escape, right click and Close at each step: no file, the clipboard
/// left alone, no notification.
#[test]
fn cancelling() {
    let Some(mut shot) = Shot::start(1) else { return };
    let mut app = App::open(&shot.session, RED, BLUE);
    let (wx, wy) = window_place(&shot.session, RED, WIN.0 / 2);
    app.own_clipboard(&mut shot.session, (wx + 20, wy + 20));
    let banners = shot.banners();
    let mid = (wx + WIN.0 / 2, wy + WIN.1 / 2);
    let mut opened = 0;
    let mut cancel = |shot: &mut Shot, app: &mut App, what: &str, open: &dyn Fn(&mut Shot) -> Option<Reply>, steps: &str| {
        let reply = open(shot);
        opened += 1;
        shot.picker_open(opened);
        shot.session.input(steps);
        match reply {
            Some(reply) => {
                let err = shot.answer(app, reply).expect_err(what);
                assert!(error_message(err).contains("cancelled"), "{what}");
            }
            None => {
                let deadline = Instant::now() + Duration::from_secs(10);
                while shot.session.log().matches("picker closed result=Cancelled").count() < opened {
                    assert!(Instant::now() < deadline, "{what}: not cancelled:\n{}", shot.session.log());
                    app.pump(50);
                }
            }
        }
        app.pump_for(300);
    };
    let region = |shot: &mut Shot| Some(shot.capture(&[("mode", Value::from("region"))]));
    let window = |shot: &mut Shot| Some(shot.capture(&[("mode", Value::from("window"))]));
    let overlay = |shot: &mut Shot| Some(shot.capture(&[("mode", Value::from("overlay"))]));
    let print = |shot: &mut Shot| {
        shot.session.input("tap 99");
        None
    };
    cancel(&mut shot, &mut app, "Escape at once", &region, "tap 1");
    cancel(&mut shot, &mut app, "a right click mid-drag", &region, &format!("move {} {}\nbutton 272 1\nmove {} {}\nbutton 273 1\nbutton 273 0\nbutton 272 0", mid.0, mid.1, mid.0 + 50, mid.1 + 50));
    cancel(&mut shot, &mut app, "a right click over a window", &window, &format!("move {} {}\nbutton 273 1\nbutton 273 0", mid.0, mid.1));
    cancel(&mut shot, &mut app, "Escape after a region was dragged out", &overlay, &format!("move {} {}\nbutton 272 1\nmove {} {}\nbutton 272 0\ntap 1", mid.0, mid.1, mid.0 + 80, mid.1 + 60));
    // The timer menu: Escape closes it, a second one the overlay.
    cancel(&mut shot, &mut app, "Escape with the timer menu open", &print, "tap 20\ntap 108\ntap 1\ntap 1");
    // Close, from the keyboard: Shift+Tab is the last button.
    cancel(&mut shot, &mut app, "Close", &print, "tap 42 15\ntap 28");
    assert!(shot.saved().is_empty(), "no file: {:?}", shot.saved());
    assert!(!app.state.lost_clipboard, "the clipboard was left alone");
    assert!(app.state.selection.as_ref().is_some_and(|(_, t)| t.iter().any(|t| t == TEXT) && !t.iter().any(|t| t == PNG)));
    app.pump_for(500);
    assert_eq!(shot.banners(), banners, "no notification");
    assert!(!shot.session.log().contains("screenshot taken path="));
}

/// The overlay from Print with the keyboard only: switching modes while
/// picking, a region made with the arrows, Tab along the toolbar to
/// Capture.
#[test]
fn overlay_with_the_keyboard() {
    let Some(mut shot) = Shot::start(1) else { return };
    let mut app = App::open(&shot.session, RED, BLUE);
    let banners = shot.banners();
    // The shell binds its keys again once the settings are read at start;
    // a key pressed while it does is lost (on a busy machine the window
    // can be up before that).
    shot.session.wait_for_log("shell keys bound again", Duration::from_secs(10));
    shot.session.input("tap 99");
    shot.picker_open(1);
    assert!(shot.session.log().contains("mode=Overlay { kind: Region, record: false, allow_record: true"), "Print: the overlay, starting on a region:\n{}", shot.session.log());
    // W, C, R: window, screen, region again; T and Escape: the timer
    // menu opened and closed; Down: the middle quarter (320, 180,
    // 640 × 360), Right: 10 px on, Ctrl+Right: 10 px wider.
    shot.session.input("tap 17\ntap 46\ntap 19\ntap 20\ntap 1\ntap 108\ntap 106\ntap 29 106");
    // Tab along Region, Window, Screen, Screenshot, Record, Show Pointer,
    // Timer to Capture, and Space.
    shot.session.input(&"tap 15\n".repeat(8));
    shot.session.input("tap 57");
    let deadline = Instant::now() + Duration::from_secs(20);
    while shot.saved().is_empty() {
        assert!(Instant::now() < deadline, "nothing saved:\n{}", shot.session.log());
        app.pump(50);
    }
    assert!(shot.session.log().contains("target: Area(Rect { x: 330, y: 180, width: 650, height: 360 })"), "the region the keys made:\n{}", shot.session.log());
    let path = shot.saved().remove(0);
    let image = saved_and_copied(&mut app, &path);
    assert_eq!((image.w, image.h), (650, 360));
    assert!(shot.session.wait_for_log("new layer surface namespace=\"helix-notification\"", Duration::from_secs(10)) && shot.banners() > banners, "announced");
}

/// A delay: the countdown shows on the screen but not in the image, and
/// the freeze comes when it ends (what changed during it is in the
/// image, what changes while picking is not).
#[test]
fn delay() {
    let Some(mut shot) = Shot::start(1) else { return };
    let mut app = App::open(&shot.session, RED, RED);
    let (wx, wy) = window_place(&shot.session, RED, WIN.0);
    let reply = shot.capture(&[("mode", Value::from("region")), ("delay", Value::from(3u32))]);
    assert!(shot.session.wait_for_log("countdown seconds=3", Duration::from_secs(10)), "a countdown:\n{}", shot.session.log());
    // The window changes during the countdown.
    app.paint(GREEN, GREEN);
    app.until("the green frame shown", |c| c.shown);
    assert!(shot.session.wait_for_log("new layer surface namespace=\"helix-countdown\"", Duration::from_secs(10)));
    // The countdown in the middle of the monitor, over the window.
    let middle = (SIZE.0 / 2, SIZE.1 / 2);
    let during = Image::from_snapshot(shot.session.fresh_snapshot());
    assert!(!shot.session.log().contains("picker open"), "no picker before the countdown ends");
    let shown = during.at(middle.0, middle.1);
    assert!(shown != RED && shown != GREEN, "the countdown is shown ({shown:?})");
    shot.picker_open(1);
    assert!(shot.session.log().contains("countdown over"));
    app.paint(BLUE, BLUE);
    app.until("the blue frame shown", |c| c.shown);
    app.pump_for(300);
    // Around the middle, where the countdown was.
    let (x0, y0) = ((middle.0 as i32 - 100).max(wx), (middle.1 as i32 - 80).max(wy));
    let (x1, y1) = ((middle.0 as i32 + 100).min(wx + WIN.0), (middle.1 as i32 + 80).min(wy + WIN.1));
    shot.session.input(&format!("move {x0} {y0}\nbutton 272 1\nmove {x1} {y1}\nbutton 272 0"));
    let result = shot.answer(&mut app, reply).expect("a region");
    let image = saved_and_copied(&mut app, &saved_path(&result));
    assert_eq!(image.count(GREEN), (image.w * image.h) as usize, "only the window as it was when the countdown ended: no countdown, nothing later");
}

/// Annotate Before Saving: with the annotator installed the overlay offers
/// it (A); the screenshot is then saved and opened in the annotator, and
/// neither copied nor announced (the annotator saves or copies it).
#[test]
fn annotate_before_saving() {
    let Some(mut shot) = Shot::start_with(1, true) else { return };
    let mut app = App::open(&shot.session, RED, BLUE);
    let (wx, wy) = window_place(&shot.session, RED, WIN.0 / 2);
    app.own_clipboard(&mut shot.session, (wx + 20, wy + 20));
    let banners = shot.banners();
    shot.session.wait_for_log("shell keys bound again", Duration::from_secs(10));
    shot.session.input("tap 99");
    shot.picker_open(1);
    assert!(shot.session.log().contains("delay: 0, annotate: true }"), "the overlay offers Annotate Before Saving:\n{}", shot.session.log());
    // A, a region over the window, Enter.
    let (x0, y0, x1, y1) = (wx + 10, wy + 10, wx + WIN.0 - 10, wy + WIN.1 - 10);
    shot.session.input(&format!("tap 30\nmove {x0} {y0}\nbutton 272 1\nmove {x1} {y1}\nbutton 272 0\ntap 28"));
    let annotated = shot.session.home().join("annotated");
    let deadline = Instant::now() + Duration::from_secs(20);
    while !annotated.exists() {
        assert!(Instant::now() < deadline, "the annotator was not started:\n{}", shot.session.log());
        app.pump(50);
    }
    let saved = shot.saved();
    assert_eq!(saved.len(), 1, "{saved:?}");
    let opened = std::fs::read_to_string(&annotated).unwrap();
    assert_eq!(opened.trim_end(), saved[0].to_string_lossy(), "the annotator opens the screenshot saved");
    let image = Image::read(&std::fs::read(&saved[0]).unwrap());
    assert_eq!((image.w, image.h), ((x1 - x0) as u32, (y1 - y0) as u32));
    app.pump_for(500);
    assert!(!app.state.lost_clipboard, "not copied");
    assert_eq!(shot.banners(), banners, "not announced");
}
