//! `org.gnome.Shell.Screenshot` (helixdesktop/spec
//! `contracts/dbus/org.gnome.Shell.Screenshot.md`), Helix's own
//! `org.helixdesktop.Screenshot` (`contracts/dbus/org.helixdesktop.Screenshot.md`)
//! and the screenshot keys (`contracts/gsettings/shell-keys.md`).
//!
//! The flows live here; the UI thread only provides primitives, asked for
//! with [`Job`]s: capture into a file (through the compositor), let the
//! user pick an area / a point / what to capture (over a frozen picture
//! of the screen), count down, and flash an area.

use std::fs::File;
use std::io::{Read, Seek, Write};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use gio::prelude::*;
use tokio::sync::{mpsc, oneshot};
use zbus::fdo;
use zbus::message::Header;
use zbus::zvariant::{OwnedValue, Value};
use zbus::{interface, Connection};

use crate::UiEvent;
use helix_i18n::trf;

pub const OBJECT_PATH: &str = "/org/gnome/Shell/Screenshot";

/// Well-known names whose owners may use the interface.
pub const ALLOWED_CALLERS: [&str; 2] = ["org.freedesktop.impl.portal.desktop.helix", "org.gnome.Screenshot"];

const CANCELLED: &str = "Operation was cancelled";

/// The longest delay (seconds) asked for.
pub const MAX_DELAY: u32 = 99;

/// The delays the overlay's timer menu offers (seconds; 0 is none).
pub const TIMER_CHOICES: [u32; 4] = [0, 3, 5, 10];

/// A rectangle in logical layout coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    pub fn new(x: i32, y: i32, width: i32, height: i32) -> Self {
        Self { x, y, width, height }
    }

    /// The part inside `other` (empty when none).
    pub fn intersect(self, other: Rect) -> Rect {
        let x0 = self.x.max(other.x);
        let y0 = self.y.max(other.y);
        let x1 = (self.x + self.width).min(other.x + other.width);
        let y1 = (self.y + self.height).min(other.y + other.height);
        Rect::new(x0, y0, (x1 - x0).max(0), (y1 - y0).max(0))
    }

    pub fn is_empty(self) -> bool {
        self.width <= 0 || self.height <= 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Screen,
    /// The focused window, with the compositor's title bar or not.
    Window { frame: bool },
    /// The window at a point (layout coordinates), with its title bar.
    WindowAt(i32, i32),
    Area(Rect),
    /// The monitor under the pointer.
    PointerOutput,
}

/// What a capture takes (Hyprshot's modes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A rectangle the user drags out.
    Region,
    /// A window.
    Window,
    /// A monitor (an output).
    Output,
}

impl Kind {
    /// `region`, `window` or `output` (the D-Bus and command-line names).
    pub fn parse(name: &str) -> Option<Kind> {
        match name {
            "region" | "area" => Some(Kind::Region),
            "window" => Some(Kind::Window),
            "output" | "screen" => Some(Kind::Output),
            _ => None,
        }
    }
}

/// What the user is asked to pick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickMode {
    /// Drag out a rectangle (`SelectArea`).
    Area,
    /// Click a pixel.
    Point,
    /// Click a window (`PickWindow`).
    Window,
    /// Click or tap a window to inspect it (`helixctl pick`,
    /// `org.helixdesktop.WindowPick`): as [`Self::Window`], answered with
    /// the point.
    Inspect,
    /// The capture overlay (helixdesktop/spec
    /// `org.helixdesktop.Screenshot.md`, "Capture overlay"): its toolbar
    /// starting on `kind`, with Record chosen or not, whether recording
    /// may be chosen at all, the pointer shown or not, the timer, and
    /// whether "Annotate Before Saving" is offered (the annotator,
    /// helixdesktop/apps#218, is installed).
    Overlay { kind: Kind, record: bool, allow_record: bool, pointer: bool, delay: u32, annotate: bool },
    /// One kind straight away, with no toolbar (the direct shortcuts and
    /// `helix-screenshot --mode`): a region is taken when the drag ends, a
    /// window or monitor when clicked.
    Direct(Kind),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Picked {
    Cancelled,
    /// Another pick is in progress.
    Busy,
    Area(Rect),
    Point(i32, i32),
    /// The overlay's or a direct pick's choice: what, recorded or not,
    /// with the pointer or not, after a delay (seconds) or at once, and
    /// to be annotated before saving or not.
    Shot { target: Shot, record: bool, pointer: bool, delay: u32, annotate: bool },
}

/// What a pick chose to capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shot {
    Area(Rect),
    /// A whole monitor.
    Output(Rect),
    /// A window: where it is, and a point on it.
    Window { rect: Rect, at: (i32, i32) },
}

impl Shot {
    pub fn rect(self) -> Rect {
        match self {
            Shot::Area(r) | Shot::Output(r) | Shot::Window { rect: r, .. } => r,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureError {
    Locked,
    NoWindow,
    Invalid,
    Failed,
    /// No compositor capture (not started by the compositor).
    Unavailable,
}

/// A picture of the whole layout taken before picking (the freeze), to
/// show under the picker and to crop from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frozen {
    /// The layout rectangle the picture covers.
    pub area: Rect,
    pub width: u32,
    pub height: u32,
    /// RGBA rows, not premultiplied.
    pub rgba: Vec<u8>,
}

impl Frozen {
    /// The PNG image `png` of layout rectangle `area`.
    pub fn decode(png_bytes: &[u8], area: Rect) -> Option<Frozen> {
        let mut decoder = png::Decoder::new(std::io::Cursor::new(png_bytes));
        decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
        let mut reader = decoder.read_info().ok()?;
        let mut buf = vec![0; reader.output_buffer_size()];
        let info = reader.next_frame(&mut buf).ok()?;
        buf.truncate(info.buffer_size());
        let rgba = match info.color_type {
            png::ColorType::Rgba => buf,
            png::ColorType::Rgb => buf.as_chunks::<3>().0.iter().flat_map(|p| [p[0], p[1], p[2], 255]).collect(),
            png::ColorType::GrayscaleAlpha => buf.as_chunks::<2>().0.iter().flat_map(|p| [p[0], p[0], p[0], p[1]]).collect(),
            png::ColorType::Grayscale => buf.iter().flat_map(|&g| [g, g, g, 255]).collect(),
            png::ColorType::Indexed => return None,
        };
        (area.width > 0 && area.height > 0 && info.width > 0).then_some(Frozen { area, width: info.width, height: info.height, rgba })
    }

    /// Image pixels per logical pixel.
    pub fn scale(&self) -> f64 {
        f64::from(self.width) / f64::from(self.area.width.max(1))
    }

    /// The image pixels of layout rectangle `r` (clipped to the picture):
    /// (width, height, RGBA rows) and the part of `r` that was inside.
    pub fn crop(&self, r: Rect) -> Option<(u32, u32, Vec<u8>, Rect)> {
        let inside = r.intersect(self.area);
        if inside.is_empty() {
            return None;
        }
        let s = self.scale();
        let px = |v: i32, origin: i32, max: u32| ((f64::from(v - origin) * s).round().max(0.0) as u32).min(max);
        let (x0, x1) = (px(inside.x, self.area.x, self.width), px(inside.x + inside.width, self.area.x, self.width));
        let (y0, y1) = (px(inside.y, self.area.y, self.height), px(inside.y + inside.height, self.area.y, self.height));
        let (w, h) = (x1.saturating_sub(x0), y1.saturating_sub(y0));
        if w == 0 || h == 0 {
            return None;
        }
        let mut out = Vec::with_capacity(w as usize * h as usize * 4);
        for y in y0..y1 {
            let row = (y as usize * self.width as usize + x0 as usize) * 4;
            out.extend_from_slice(&self.rgba[row..row + w as usize * 4]);
        }
        Some((w, h, out, inside))
    }

    /// [`Frozen::crop`] as a PNG file's bytes.
    pub fn crop_png(&self, r: Rect) -> Option<(Vec<u8>, Rect)> {
        let (w, h, rgba, inside) = self.crop(r)?;
        Some((encode_png(w, h, &rgba)?, inside))
    }
}

/// RGBA rows as a PNG file's bytes.
pub fn encode_png(width: u32, height: u32, rgba: &[u8]) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut bytes, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder.write_header().ok()?;
        writer.write_image_data(rgba).ok()?;
    }
    Some(bytes)
}

/// The frozen screen: as shown (no pointer), and with the pointer drawn
/// when it may be wanted.
#[derive(Debug, Clone)]
pub struct Freeze {
    pub plain: Arc<Frozen>,
    pub pointer: Option<Arc<Frozen>>,
}

/// Work for the UI thread.
#[derive(Debug)]
pub enum Job {
    /// Write a PNG of `target` into `file`; reply with the rectangle captured.
    Capture { target: Target, cursor: bool, file: File, reply: oneshot::Sender<Result<Rect, CaptureError>> },
    /// Let the user pick; over `frozen` (the frozen screen) when given.
    Pick { mode: PickMode, frozen: Option<Arc<Frozen>>, reply: oneshot::Sender<Picked> },
    Flash(Rect),
    /// Put the PNG image in this file on the clipboard.
    Copy(File),
    /// Count down `seconds` on every monitor, then take the countdown away
    /// and reply (it is gone before any capture asked for after it).
    Countdown { seconds: u32, reply: oneshot::Sender<()> },
}

/// A [`Job`] that can travel in a (`Clone`, `PartialEq`) [`UiEvent`].
#[derive(Debug, Clone)]
pub struct JobSlot(Arc<Mutex<Option<Job>>>);

impl JobSlot {
    pub fn new(job: Job) -> Self {
        Self(Arc::new(Mutex::new(Some(job))))
    }

    pub fn take(&self) -> Option<Job> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).take()
    }
}

impl PartialEq for JobSlot {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// What to capture and what to do with it (`org.helixdesktop.Screenshot`
/// `Capture`'s options; the keys and the overlay make the same).
#[derive(Debug)]
pub struct Request {
    /// `None`: the capture overlay (or, with `screen`, every monitor).
    pub kind: Option<Kind>,
    /// Every monitor at once, no picking (GNOME's `screenshot` key,
    /// gnome-screenshot's default).
    pub screen: bool,
    /// The focused window or the monitor under the pointer, without
    /// picking.
    pub active: bool,
    /// Pick over a picture of the screen taken first.
    pub freeze: bool,
    pub pointer: bool,
    /// A window's title bar drawn by the compositor (active window only).
    pub frame: bool,
    /// Seconds to count down first (picking: the freeze, and the picker,
    /// come after it).
    pub delay: u32,
    pub save: bool,
    /// Where to save; the Screenshots folder when `None`.
    pub path: Option<PathBuf>,
    /// Replace a file already at `path` (else a free name is found).
    pub overwrite: bool,
    pub copy: bool,
    pub notify: bool,
    /// The notification's time on screen (ms; -1 the default, 0 until
    /// dismissed).
    pub notify_timeout: i32,
    pub flash: bool,
    /// Also write the PNG image into this file.
    pub raw: Option<File>,
    /// The overlay may offer Record (keys only: the shell records for
    /// itself), and starts on it.
    pub allow_record: bool,
    pub record: bool,
}

impl Default for Request {
    fn default() -> Self {
        Self {
            kind: None,
            screen: false,
            active: false,
            freeze: true,
            pointer: false,
            frame: true,
            delay: 0,
            save: true,
            path: None,
            overwrite: false,
            copy: true,
            notify: true,
            notify_timeout: -1,
            flash: true,
            raw: None,
            allow_record: false,
            record: false,
        }
    }
}

impl Request {
    /// The request `Capture`'s options make (unknown keys are ignored, as
    /// D-Bus option dictionaries are).
    pub fn from_options(options: &std::collections::HashMap<String, OwnedValue>) -> Result<Request, String> {
        let mut req = Request::default();
        let flag = |key: &str, default: bool| options.get(key).and_then(|v| bool::try_from(v).ok()).unwrap_or(default);
        if let Some(mode) = options.get("mode") {
            let mode = <&str>::try_from(mode).map_err(|_| "mode must be a string".to_owned())?;
            req.kind = match mode {
                "overlay" | "" => None,
                "screen" => {
                    req.screen = true;
                    None
                }
                other => Some(Kind::parse(other).filter(|_| other != "area").ok_or_else(|| format!("unknown mode “{other}”"))?),
            };
        }
        req.active = flag("active", false);
        if req.active && !matches!(req.kind, Some(Kind::Window | Kind::Output)) {
            return Err("active needs the window or output mode".into());
        }
        req.freeze = flag("freeze", true);
        req.pointer = flag("pointer", false);
        req.frame = flag("frame", true);
        if let Some(delay) = options.get("delay") {
            req.delay = u32::try_from(delay).map_err(|_| "delay must be a uint32".to_owned())?.min(MAX_DELAY);
        }
        req.save = flag("save", true);
        if let Some(path) = options.get("path") {
            let path = <&str>::try_from(path).map_err(|_| "path must be a string".to_owned())?;
            if !path.is_empty() {
                if !Path::new(path).is_absolute() {
                    return Err("path must be absolute".into());
                }
                req.path = Some(PathBuf::from(path));
            }
        }
        req.overwrite = flag("overwrite", false);
        req.copy = flag("copy", true);
        req.notify = flag("notify", true);
        if let Some(t) = options.get("notify-timeout") {
            req.notify_timeout = i32::try_from(t).map_err(|_| "notify-timeout must be an int32".to_owned())?;
        }
        req.flash = flag("flash", true);
        if let Some(fd) = options.get("raw-fd") {
            let Value::Fd(fd) = &**fd else { return Err("raw-fd must be a file descriptor".into()) };
            let owned = fd.as_fd().try_clone_to_owned().map_err(|e| e.to_string())?;
            req.raw = Some(File::from(owned));
        }
        Ok(req)
    }
}

/// What a capture came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// A screenshot: the file saved (if saved) and the layout rectangle
    /// captured.
    Taken { path: Option<PathBuf>, area: Rect },
    /// The overlay's Record was chosen: start recording this.
    Record { target: Target, pointer: bool },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShootError {
    /// The user cancelled (Escape, right click, Close).
    Cancelled,
    /// Another pick is in progress.
    Busy,
    Capture(CaptureError),
    /// Saving the file failed.
    Io(String),
}

impl From<CaptureError> for ShootError {
    fn from(err: CaptureError) -> Self {
        ShootError::Capture(err)
    }
}

/// Hands jobs to the UI.
#[derive(Clone)]
pub struct Screens {
    ui: mpsc::UnboundedSender<UiEvent>,
    /// Where "Screenshot captured" goes (none in some tests).
    center: Option<crate::notifications::Center>,
}

impl Screens {
    pub fn new(ui: mpsc::UnboundedSender<UiEvent>) -> Self {
        Self { ui, center: None }
    }

    pub fn with_notifications(ui: mpsc::UnboundedSender<UiEvent>, center: crate::notifications::Center) -> Self {
        Self { ui, center: Some(center) }
    }

    fn send(&self, job: Job) -> bool {
        self.ui.send(UiEvent::Screenshot(JobSlot::new(job))).is_ok()
    }

    pub async fn capture(&self, target: Target, cursor: bool, file: File) -> Result<Rect, CaptureError> {
        let (reply, answer) = oneshot::channel();
        if !self.send(Job::Capture { target, cursor, file, reply }) {
            return Err(CaptureError::Unavailable);
        }
        answer.await.unwrap_or(Err(CaptureError::Unavailable))
    }

    /// Capture into memory: the PNG file's bytes and the rectangle.
    pub async fn capture_bytes(&self, target: Target, cursor: bool) -> Result<(Vec<u8>, Rect), CaptureError> {
        let mut file = memfd().ok_or(CaptureError::Failed)?;
        let sent = file.try_clone().map_err(|_| CaptureError::Failed)?;
        let rect = self.capture(target, cursor, sent).await?;
        let mut bytes = Vec::new();
        file.rewind().and_then(|_| file.read_to_end(&mut bytes)).map_err(|_| CaptureError::Failed)?;
        if bytes.is_empty() {
            return Err(CaptureError::Failed);
        }
        Ok((bytes, rect))
    }

    pub async fn pick(&self, mode: PickMode) -> Picked {
        self.pick_over(mode, None).await
    }

    /// Let the user pick over `frozen` (a picture of the screen).
    pub async fn pick_over(&self, mode: PickMode, frozen: Option<Arc<Frozen>>) -> Picked {
        let (reply, answer) = oneshot::channel();
        if !self.send(Job::Pick { mode, frozen, reply }) {
            return Picked::Cancelled;
        }
        answer.await.unwrap_or(Picked::Cancelled)
    }

    pub fn flash(&self, area: Rect) {
        self.send(Job::Flash(area));
    }

    /// Count down `seconds` (nothing for 0); the countdown is gone when
    /// this returns.
    pub async fn countdown(&self, seconds: u32) {
        if seconds == 0 {
            return;
        }
        let (reply, answer) = oneshot::channel();
        if self.send(Job::Countdown { seconds, reply }) {
            let _ = answer.await;
        }
    }

    /// The freeze: the whole layout now, without the pointer and (when
    /// `pointer`) with it. `None` when it cannot be taken (the pick then
    /// runs over the live screen).
    pub async fn freeze(&self, pointer: bool) -> Option<Freeze> {
        let plain = self.frozen(false).await?;
        let with_pointer = if pointer { self.frozen(true).await } else { None };
        Some(Freeze { plain, pointer: with_pointer })
    }

    async fn frozen(&self, cursor: bool) -> Option<Arc<Frozen>> {
        let (bytes, area) = match self.capture_bytes(Target::Screen, cursor).await {
            Ok(shot) => shot,
            Err(err) => {
                tracing::info!(?err, "cannot freeze the screen");
                return None;
            }
        };
        let frozen = tokio::task::spawn_blocking(move || Frozen::decode(&bytes, area)).await.ok().flatten();
        if frozen.is_none() {
            tracing::info!("cannot read the frozen screen");
        }
        frozen.map(Arc::new)
    }

    /// Capture into a new file at `path` (made unique); flash if asked.
    /// Returns the path written.
    pub async fn capture_to(&self, target: Target, cursor: bool, flash: bool, path: &Path) -> Result<PathBuf, CaptureError> {
        let (path, file) = create_unique(path).map_err(|err| {
            tracing::warn!(%err, path = %path.display(), "cannot create screenshot file");
            CaptureError::Failed
        })?;
        match self.capture(target, cursor, file).await {
            Ok(rect) => {
                if flash {
                    self.flash(rect);
                }
                tracing::info!(path = %path.display(), "screenshot saved");
                Ok(path)
            }
            Err(err) => {
                let _ = std::fs::remove_file(&path);
                tracing::warn!(?err, "screenshot failed");
                Err(err)
            }
        }
    }

    /// Take a screenshot as `req` asks: pick (unless active), capture or
    /// crop the freeze, then save, copy and announce it.
    pub async fn shoot(&self, req: Request) -> Result<Outcome, ShootError> {
        let result = self.shoot_inner(req).await;
        match &result {
            Ok(Outcome::Taken { path, area }) => tracing::info!(?path, ?area, "screenshot taken"),
            Ok(Outcome::Record { .. }) => {}
            Err(err) => tracing::info!(?err, "no screenshot taken"),
        }
        result
    }

    async fn shoot_inner(&self, mut req: Request) -> Result<Outcome, ShootError> {
        if req.screen {
            self.countdown(req.delay).await;
            let (png, area) = self.capture_bytes(Target::Screen, req.pointer).await?;
            return self.deliver(&mut req, png, area, false).await;
        }
        if let (Some(kind), true) = (req.kind, req.active) {
            self.countdown(req.delay).await;
            let target = match kind {
                Kind::Window => Target::Window { frame: req.frame },
                Kind::Output => Target::PointerOutput,
                Kind::Region => return Err(ShootError::Capture(CaptureError::Invalid)),
            };
            let (png, area) = self.capture_bytes(target, req.pointer).await?;
            return self.deliver(&mut req, png, area, false).await;
        }
        let mode = match req.kind {
            Some(kind) => {
                // The freeze (and the picker) come after the countdown.
                self.countdown(req.delay).await;
                PickMode::Direct(kind)
            }
            None => {
                // Annotating needs the file, and the annotator.
                let annotate = req.save && tokio::task::spawn_blocking(|| crate::screenshot_edit::annotator().is_some()).await.unwrap_or(false);
                PickMode::Overlay { kind: Kind::Region, record: req.record && req.allow_record, allow_record: req.allow_record, pointer: req.pointer, delay: req.delay, annotate }
            }
        };
        // The overlay may turn Show Pointer on: freeze with it too.
        let freeze = if req.freeze { self.freeze(req.pointer || req.kind.is_none()).await } else { None };
        let (shot, record, pointer, delay, annotate) = match self.pick_over(mode, freeze.as_ref().map(|f| f.plain.clone())).await {
            Picked::Shot { target, record, pointer, delay, annotate } => (target, record, pointer, delay, annotate),
            Picked::Busy => return Err(ShootError::Busy),
            _ => return Err(ShootError::Cancelled),
        };
        if record {
            let target = match shot {
                Shot::Window { .. } => return Err(ShootError::Capture(CaptureError::Invalid)),
                other => Target::Area(other.rect()),
            };
            return Ok(Outcome::Record { target, pointer });
        }
        let (png, area) = if delay > 0 {
            // The overlay's timer: what was chosen, as it is when the
            // countdown ends.
            self.countdown(delay).await;
            self.capture_bytes(Target::Area(shot.rect()), pointer).await?
        } else if let Some(freeze) = freeze {
            let image = if pointer { freeze.pointer.unwrap_or(freeze.plain) } else { freeze.plain };
            let rect = shot.rect();
            tokio::task::spawn_blocking(move || image.crop_png(rect)).await.ok().flatten().ok_or(ShootError::Capture(CaptureError::Invalid))?
        } else {
            let target = match shot {
                Shot::Window { at, .. } => Target::WindowAt(at.0, at.1),
                other => Target::Area(other.rect()),
            };
            self.capture_bytes(target, pointer).await?
        };
        self.deliver(&mut req, png, area, annotate).await
    }

    /// Flash, write, save, copy and announce a screenshot; or, to
    /// `annotate` it (the overlay's "Annotate Before Saving"), save it and
    /// open it in the annotator, which then saves, copies or not.
    async fn deliver(&self, req: &mut Request, png: Vec<u8>, area: Rect, annotate: bool) -> Result<Outcome, ShootError> {
        if req.flash {
            self.flash(area);
        }
        if let Some(mut raw) = req.raw.take() {
            raw.write_all(&png).map_err(|e| ShootError::Io(e.to_string()))?;
        }
        let path = if req.save {
            let path = req.path.clone().unwrap_or_else(screenshot_path);
            let (path, mut file) = if req.overwrite {
                File::create(&path).map(|f| (path.clone(), f))
            } else {
                create_unique(&path)
            }
            .map_err(|e| ShootError::Io(trf!("Cannot save {path}: {e}", path = path.display(), e = e)))?;
            if let Err(e) = file.write_all(&png) {
                let _ = std::fs::remove_file(&path);
                return Err(ShootError::Io(trf!("Cannot save {path}: {e}", path = path.display(), e = e)));
            }
            Some(path)
        } else {
            None
        };
        if let (true, Some(file)) = (annotate, path.clone()) {
            let opened = file.clone();
            tokio::task::spawn_blocking(move || crate::screenshot_edit::annotate(&opened));
            return Ok(Outcome::Taken { path: Some(file), area });
        }
        if req.copy {
            match memfd().map(|mut file| file.write_all(&png).and_then(|_| file.rewind()).map(|_| file)) {
                Some(Ok(file)) => {
                    self.send(Job::Copy(file));
                }
                _ => tracing::warn!("cannot copy the screenshot"),
            }
        }
        if req.notify && (path.is_some() || req.copy) {
            if let Some(center) = &self.center {
                center.screenshot_captured(path.clone(), req.copy, req.notify_timeout);
            }
        }
        Ok(Outcome::Taken { path, area })
    }

    /// The screenshot UI (`InteractiveScreenshot`): the overlay, without
    /// recording; what the user picks is saved in the Screenshots folder.
    /// `Ok(None)` when cancelled.
    pub async fn interactive(&self) -> Result<Option<PathBuf>, CaptureError> {
        match self.shoot(Request::default()).await {
            Ok(Outcome::Taken { path, .. }) => Ok(path),
            Ok(Outcome::Record { .. }) | Err(ShootError::Cancelled) => Ok(None),
            Err(ShootError::Capture(err)) => Err(err),
            Err(_) => Err(CaptureError::Failed),
        }
    }

    /// Let the user click a pixel; its sRGB color.
    pub async fn pick_color(&self) -> Result<Option<(f64, f64, f64)>, CaptureError> {
        let (x, y) = match self.pick(PickMode::Point).await {
            Picked::Point(x, y) => (x, y),
            Picked::Busy => return Err(CaptureError::Failed),
            _ => return Ok(None),
        };
        let dir = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
        let (path, file) = create_unique(&dir.join("helix-color.png")).map_err(|_| CaptureError::Failed)?;
        let result = self.capture(Target::Area(Rect::new(x, y, 1, 1)), false, file).await;
        let bytes = std::fs::read(&path);
        let _ = std::fs::remove_file(&path);
        result?;
        let rgb = bytes.ok().and_then(|b| first_pixel(&b)).ok_or(CaptureError::Failed)?;
        Ok(Some(rgb))
    }
}

/// The top-left pixel of a PNG image, as sRGB values from 0 to 1.
pub fn first_pixel(png_bytes: &[u8]) -> Option<(f64, f64, f64)> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(png_bytes));
    decoder.set_transformations(png::Transformations::EXPAND);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader.next_frame(&mut buf).ok()?;
    let channels = info.color_type.samples();
    if info.bit_depth != png::BitDepth::Eight || channels < 3 || buf.len() < 3 {
        return None;
    }
    let c = |i: usize| f64::from(buf[i]) / 255.0;
    Some((c(0), c(1), c(2)))
}

/// `$XDG_PICTURES_DIR`, or the home directory if it doesn't exist.
pub fn pictures_dir() -> PathBuf {
    gio::glib::user_special_dir(gio::glib::UserDirectory::Pictures)
        .filter(|d| d.is_dir())
        .unwrap_or_else(gio::glib::home_dir)
}

/// Where a `filename` argument is saved: absolute paths as they are, base
/// names in `pictures`; always ending in `.png`.
pub fn resolve(filename: &str, pictures: &Path) -> PathBuf {
    let path = Path::new(filename);
    let mut path = if path.is_absolute() { path.to_path_buf() } else { pictures.join(path) };
    let is_png = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("png"));
    if !is_png {
        let mut name = path.file_name().map(|n| n.to_os_string()).unwrap_or_default();
        name.push(".png");
        path.set_file_name(name);
    }
    path
}

/// Create `path`, or `name (2).png`, `name (3).png`, … if it is taken.
pub fn create_unique(path: &Path) -> std::io::Result<(PathBuf, File)> {
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let ext = path.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    for n in 1..1000 {
        let candidate = if n == 1 { path.to_path_buf() } else { path.with_file_name(format!("{stem} ({n}){ext}")) };
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&candidate) {
            Ok(file) => return Ok((candidate, file)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(std::io::Error::other("no free file name"))
}

/// `Screenshot From YYYY-MM-DD HH-MM-SS.png` in the Screenshots folder of
/// the pictures directory (created if needed).
pub fn screenshot_path() -> PathBuf {
    let dir = pictures_dir().join("Screenshots");
    if let Err(err) = std::fs::create_dir_all(&dir) {
        tracing::warn!(%err, dir = %dir.display(), "cannot create the Screenshots folder");
    }
    let stamp = gio::glib::DateTime::now_local()
        .and_then(|now| now.format("%Y-%m-%d %H-%M-%S"))
        .map(|s| s.to_string())
        .unwrap_or_else(|_| "unknown time".into());
    dir.join(screenshot_name(&stamp))
}

pub fn screenshot_name(stamp: &str) -> String {
    trf!("Screenshot From {stamp}.png", stamp = stamp)
}

/// Whether the caller owns one of [`ALLOWED_CALLERS`] and is not
/// sandboxed: an app could otherwise ship under one of those IDs (a
/// Flatpak may own its own ID as a bus name).
pub(crate) async fn allowed(conn: &Connection, header: &Header<'_>) -> bool {
    crate::caller::owns_any(conn, header, &ALLOWED_CALLERS).await && !crate::caller::sandboxed(conn, header).await
}

async fn check(conn: &Connection, header: &Header<'_>) -> fdo::Result<()> {
    if allowed(conn, header).await {
        Ok(())
    } else {
        Err(fdo::Error::AccessDenied("screenshots are restricted".into()))
    }
}

fn positive(width: i32, height: i32) -> fdo::Result<()> {
    if width > 0 && height > 0 {
        Ok(())
    } else {
        Err(fdo::Error::InvalidArgs(format!("invalid size {width}x{height}")))
    }
}

/// The served `org.gnome.Shell.Screenshot` object.
pub struct Screenshot {
    pub screens: Screens,
}

impl Screenshot {
    async fn save(&self, target: Target, cursor: bool, flash: bool, filename: &str) -> (bool, String) {
        let path = resolve(filename, &pictures_dir());
        match self.screens.capture_to(target, cursor, flash, &path).await {
            Ok(path) => (true, path.to_string_lossy().into_owned()),
            Err(_) => (false, String::new()),
        }
    }
}

#[interface(name = "org.gnome.Shell.Screenshot")]
impl Screenshot {
    async fn interactive_screenshot(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] conn: &Connection,
    ) -> fdo::Result<(bool, String)> {
        check(conn, &header).await?;
        match self.screens.interactive().await {
            Ok(Some(path)) => Ok((true, gio::File::for_path(&path).uri().to_string())),
            Ok(None) => Ok((false, String::new())),
            Err(_) => Err(fdo::Error::Failed("cannot take a screenshot now".into())),
        }
    }

    async fn screenshot(
        &self,
        include_cursor: bool,
        flash: bool,
        filename: &str,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] conn: &Connection,
    ) -> fdo::Result<(bool, String)> {
        check(conn, &header).await?;
        Ok(self.save(Target::Screen, include_cursor, flash, filename).await)
    }

    async fn screenshot_window(
        &self,
        include_frame: bool,
        include_cursor: bool,
        flash: bool,
        filename: &str,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] conn: &Connection,
    ) -> fdo::Result<(bool, String)> {
        check(conn, &header).await?;
        Ok(self.save(Target::Window { frame: include_frame }, include_cursor, flash, filename).await)
    }

    #[allow(clippy::too_many_arguments)]
    async fn screenshot_area(
        &self,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        flash: bool,
        filename: &str,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] conn: &Connection,
    ) -> fdo::Result<(bool, String)> {
        check(conn, &header).await?;
        positive(width, height)?;
        Ok(self.save(Target::Area(Rect::new(x, y, width, height)), false, flash, filename).await)
    }

    async fn pick_color(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] conn: &Connection,
    ) -> fdo::Result<std::collections::HashMap<String, OwnedValue>> {
        check(conn, &header).await?;
        match self.screens.pick_color().await {
            Ok(Some((r, g, b))) => {
                let color = OwnedValue::try_from(Value::from((r, g, b))).map_err(|e| fdo::Error::Failed(e.to_string()))?;
                Ok(std::collections::HashMap::from([("color".to_owned(), color)]))
            }
            Ok(None) => Err(fdo::Error::Failed(CANCELLED.into())),
            Err(_) => Err(fdo::Error::Failed("cannot pick a color now".into())),
        }
    }

    async fn flash_area(
        &self,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] conn: &Connection,
    ) -> fdo::Result<()> {
        check(conn, &header).await?;
        positive(width, height)?;
        self.screens.flash(Rect::new(x, y, width, height));
        Ok(())
    }

    async fn select_area(
        &self,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] conn: &Connection,
    ) -> fdo::Result<(i32, i32, i32, i32)> {
        check(conn, &header).await?;
        match self.screens.pick(PickMode::Area).await {
            Picked::Area(r) => Ok((r.x, r.y, r.width, r.height)),
            Picked::Busy => Err(fdo::Error::Failed("another selection is in progress".into())),
            _ => Err(fdo::Error::Failed(CANCELLED.into())),
        }
    }
}

/// Helix's window pick for the Screenshot portal (helixdesktop/spec
/// `org.gnome.Shell.Screenshot.md`, "Picking a window"), at the same object.
pub struct WindowPicker {
    pub screens: Screens,
}

#[interface(name = "org.helixdesktop.ScreenshotWindowPicker")]
impl WindowPicker {
    /// Let the user click a window and capture it: (success, file used).
    async fn pick_window(
        &self,
        include_cursor: bool,
        flash: bool,
        filename: &str,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] conn: &Connection,
    ) -> fdo::Result<(bool, String)> {
        check(conn, &header).await?;
        let path = resolve(filename, &pictures_dir());
        loop {
            let (x, y) = match self.screens.pick(PickMode::Window).await {
                Picked::Point(x, y) => (x, y),
                Picked::Busy => return Err(fdo::Error::Failed("another selection is in progress".into())),
                _ => return Err(fdo::Error::Failed(CANCELLED.into())),
            };
            match self.screens.capture_to(Target::WindowAt(x, y), include_cursor, flash, &path).await {
                Ok(path) => return Ok((true, path.to_string_lossy().into_owned())),
                // No window there: pick again.
                Err(CaptureError::NoWindow) => continue,
                Err(_) => return Ok((false, String::new())),
            }
        }
    }
}

/// The window pick of `helixctl pick` (helixdesktop/spec
/// `org.helixdesktop.Windows.md`, "Picking"): the compositor's
/// `org.helixdesktop.Windows.PickWindow` asks; the user clicks or taps a
/// window (or moves a point with the arrows and presses Enter), and the
/// point goes back for the compositor to tell which window is there.
/// Escape or a right click cancels. Only the compositor may ask.
pub struct WindowPick {
    pub screens: Screens,
}

/// The bus name of the compositor's `org.helixdesktop.Windows`.
pub const WINDOWS_BUS_NAME: &str = "org.helixdesktop.Windows";

#[interface(name = "org.helixdesktop.WindowPick")]
impl WindowPick {
    /// The point picked, in layout coordinates.
    async fn pick_point(&self, #[zbus(header)] header: Header<'_>, #[zbus(connection)] conn: &Connection) -> fdo::Result<(i32, i32)> {
        crate::caller::require_owner(conn, &header, &[WINDOWS_BUS_NAME]).await?;
        match self.screens.pick(PickMode::Inspect).await {
            Picked::Point(x, y) => Ok((x, y)),
            Picked::Busy => Err(fdo::Error::Failed("another selection is in progress".into())),
            _ => Err(fdo::Error::Failed(CANCELLED.into())),
        }
    }
}

/// Helix's own screenshot interface (helixdesktop/spec
/// `org.helixdesktop.Screenshot.md`), at the same object, for the
/// Screenshot app: Hyprshot's modes, the freeze, the overlay and what
/// happens to the image, in one call.
pub struct HelixScreenshot {
    pub screens: Screens,
}

#[interface(name = "org.helixdesktop.Screenshot")]
impl HelixScreenshot {
    /// Take a screenshot as `options` say; the result says where it went.
    async fn capture(
        &self,
        options: std::collections::HashMap<String, OwnedValue>,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] conn: &Connection,
    ) -> fdo::Result<std::collections::HashMap<String, OwnedValue>> {
        check(conn, &header).await?;
        let req = Request::from_options(&options).map_err(fdo::Error::InvalidArgs)?;
        match self.screens.shoot(req).await {
            Ok(Outcome::Taken { path, area }) => {
                let mut out = std::collections::HashMap::new();
                let value = |v: Value<'_>| OwnedValue::try_from(v).map_err(|e| fdo::Error::Failed(e.to_string()));
                if let Some(path) = path {
                    out.insert("path".to_owned(), value(Value::from(path.to_string_lossy().into_owned()))?);
                }
                out.insert("area".to_owned(), value(Value::from((area.x, area.y, area.width, area.height)))?);
                Ok(out)
            }
            Ok(Outcome::Record { .. }) | Err(ShootError::Cancelled) => Err(fdo::Error::Failed(CANCELLED.into())),
            Err(ShootError::Busy) => Err(fdo::Error::Failed("another selection is in progress".into())),
            Err(ShootError::Capture(CaptureError::Locked)) => Err(fdo::Error::Failed("the session is locked".into())),
            Err(ShootError::Capture(CaptureError::NoWindow)) => Err(fdo::Error::Failed("no window is focused".into())),
            Err(ShootError::Capture(err)) => Err(fdo::Error::Failed(format!("the screenshot could not be taken ({err:?})"))),
            Err(ShootError::Io(reason)) => Err(fdo::Error::Failed(reason)),
        }
    }

    /// The interface's version (1).
    #[zbus(property)]
    fn version(&self) -> u32 {
        1
    }
}

/// An anonymous file for a capture.
pub fn memfd() -> Option<File> {
    use std::os::fd::FromRawFd;
    // SAFETY: memfd_create returns a new fd we own, or -1.
    let fd = unsafe { libc::memfd_create(c"helix-capture".as_ptr(), libc::MFD_CLOEXEC) };
    // SAFETY: just created.
    (fd >= 0).then(|| unsafe { File::from_raw_fd(fd) })
}

/// Screenshot keys: `org.gnome.shell.keybindings`' and Helix's own in
/// `org.helixdesktop.shell`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenshotKey {
    /// `show-screenshot-ui`: the capture overlay.
    Ui,
    /// `screenshot`: every monitor.
    Screen,
    /// `screenshot-window`: the focused window.
    Window,
    /// Helix's `screenshot-region`: drag out a region, no toolbar.
    Region,
    /// Helix's `screenshot-pick-window`: click a window.
    PickWindow,
    /// Helix's `screenshot-output`: click a monitor.
    Output,
}

impl ScreenshotKey {
    /// What the key asks for (the overlay is [`crate::recording::Recorder::screenshot_ui`]'s).
    pub fn request(self) -> Request {
        let kind = |kind, active| Request { kind: Some(kind), active, ..Request::default() };
        match self {
            ScreenshotKey::Ui => Request { allow_record: true, ..Request::default() },
            // GNOME's `screenshot`: every monitor at once, as GNOME does
            // (the monitor under the pointer is Helix's `screenshot-output`
            // pick, or `helix-screenshot --mode output --active`).
            ScreenshotKey::Screen => Request { screen: true, ..Request::default() },
            ScreenshotKey::Window => kind(Kind::Window, true),
            ScreenshotKey::Region => kind(Kind::Region, false),
            ScreenshotKey::PickWindow => kind(Kind::Window, false),
            ScreenshotKey::Output => kind(Kind::Output, false),
        }
    }
}

/// Act on a screenshot key (not the overlay's: see
/// [`crate::recording::Recorder::screenshot_ui`]): saved, copied and
/// announced.
pub async fn run_key(screens: &Screens, key: ScreenshotKey) {
    let result = screens.shoot(key.request()).await;
    if let Err(err) = result {
        tracing::info!(?err, ?key, "no screenshot taken");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names() {
        let pictures = Path::new("/home/u/Pictures");
        assert_eq!(resolve("shot", pictures), Path::new("/home/u/Pictures/shot.png"));
        assert_eq!(resolve("shot.PNG", pictures), Path::new("/home/u/Pictures/shot.PNG"));
        assert_eq!(resolve("a.b", pictures), Path::new("/home/u/Pictures/a.b.png"));
        assert_eq!(resolve("/tmp/x.png", pictures), Path::new("/tmp/x.png"));
        assert_eq!(screenshot_name("2026-11-11 10-00-00"), "Screenshot From 2026-11-11 10-00-00.png");
    }

    #[test]
    fn never_overwrites() {
        let dir = std::env::temp_dir().join(format!("helix-shot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("shot.png");
        let (first, _) = create_unique(&path).unwrap();
        let (second, _) = create_unique(&path).unwrap();
        let (third, _) = create_unique(&path).unwrap();
        assert_eq!(first, path);
        assert_eq!(second, dir.join("shot (2).png"));
        assert_eq!(third, dir.join("shot (3).png"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn color_of_first_pixel() {
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, 2, 1);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            writer.write_image_data(&[255, 0, 51, 255, 0, 0, 0, 255]).unwrap();
        }
        assert_eq!(first_pixel(&bytes), Some((1.0, 0.0, 0.2)));
        assert_eq!(first_pixel(b"not a png"), None);
    }

    /// The freeze is cropped in image pixels (the highest scale), clipped
    /// to the layout; a crop comes back as a PNG image.
    #[test]
    fn crops_of_the_freeze() {
        // A 4 × 2 layout at scale 2 (8 × 4 pixels) at (10, 20); pixel
        // (x, y) is [x, y, 0, 255].
        let rgba: Vec<u8> = (0..4u8).flat_map(|y| (0..8u8).flat_map(move |x| [x, y, 0, 255])).collect();
        let frozen = Frozen { area: Rect::new(10, 20, 4, 2), width: 8, height: 4, rgba };
        assert_eq!(frozen.scale(), 2.0);
        let (w, h, px, inside) = frozen.crop(Rect::new(11, 21, 2, 1)).unwrap();
        assert_eq!((w, h, inside), (4, 2, Rect::new(11, 21, 2, 1)));
        assert_eq!(&px[..4], &[2, 2, 0, 255]);
        assert_eq!(&px[px.len() - 4..], &[5, 3, 0, 255]);
        // Half outside: only the part inside.
        let (w, h, _, inside) = frozen.crop(Rect::new(12, 15, 10, 6)).unwrap();
        assert_eq!((w, h, inside), (4, 2, Rect::new(12, 20, 2, 1)));
        assert!(frozen.crop(Rect::new(0, 0, 5, 5)).is_none(), "all outside");
        let (png_bytes, _) = frozen.crop_png(Rect::new(10, 20, 4, 2)).unwrap();
        let back = Frozen::decode(&png_bytes, Rect::new(10, 20, 4, 2)).unwrap();
        assert_eq!(back, frozen, "a whole crop is the freeze");
        assert!(Frozen::decode(b"not a png", Rect::new(0, 0, 1, 1)).is_none());
    }

    /// `Capture`'s options; the defaults save, copy, announce and freeze.
    #[test]
    fn capture_options() {
        let opts = |pairs: &[(&str, Value<'static>)]| -> std::collections::HashMap<String, OwnedValue> {
            pairs.iter().map(|(k, v)| ((*k).to_owned(), OwnedValue::try_from(v.clone()).unwrap())).collect()
        };
        let req = Request::from_options(&opts(&[])).unwrap();
        assert_eq!((req.kind, req.active, req.freeze, req.save, req.copy, req.notify, req.flash, req.delay), (None, false, true, true, true, true, true, 0));
        let req = Request::from_options(&opts(&[
            ("mode", Value::from("window")),
            ("active", Value::from(true)),
            ("freeze", Value::from(false)),
            ("pointer", Value::from(true)),
            ("delay", Value::from(500u32)),
            ("save", Value::from(false)),
            ("notify-timeout", Value::from(2500i32)),
            ("path", Value::from("/tmp/x.png")),
            ("unknown", Value::from(1u8)),
        ]))
        .unwrap();
        assert_eq!((req.kind, req.active, req.freeze, req.pointer, req.delay, req.save, req.notify_timeout), (Some(Kind::Window), true, false, true, MAX_DELAY, false, 2500));
        assert_eq!(req.path.as_deref(), Some(Path::new("/tmp/x.png")));
        assert_eq!(Request::from_options(&opts(&[("mode", Value::from("output"))])).unwrap().kind, Some(Kind::Output));
        assert_eq!(Request::from_options(&opts(&[("mode", Value::from("overlay"))])).unwrap().kind, None);
        let every = Request::from_options(&opts(&[("mode", Value::from("screen"))])).unwrap();
        assert!(every.screen && every.kind.is_none());
        assert!(ScreenshotKey::Screen.request().screen);
        for bad in [
            opts(&[("mode", Value::from("everything"))]),
            opts(&[("mode", Value::from(3u32))]),
            opts(&[("mode", Value::from("region")), ("active", Value::from(true))]),
            opts(&[("active", Value::from(true))]),
            opts(&[("path", Value::from("relative.png"))]),
            opts(&[("delay", Value::from("5"))]),
        ] {
            assert!(Request::from_options(&bad).is_err(), "{bad:?}");
        }
        assert_eq!(ScreenshotKey::Window.request().kind, Some(Kind::Window));
        assert!(ScreenshotKey::Window.request().active);
        assert!(ScreenshotKey::Ui.request().allow_record);
        assert_eq!(ScreenshotKey::Output.request().kind, Some(Kind::Output));
        assert!(!ScreenshotKey::Output.request().active);
    }
}
