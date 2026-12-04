//! `org.helixdesktop.Windows` (helixdesktop/spec
//! `contracts/dbus/org.helixdesktop.Windows.md`): a live view of the
//! compositor's windows for `helixctl` (helixdesktop/desktop#314), in the
//! spirit of `hyprctl clients`, `niri msg windows` and `xprop`. Each window
//! is described as JSON: what the client asked for (Wayland requests, X11
//! properties) and what Helix decided (geometry, frame, workspace, which
//! moves are allowed and why).
//!
//! Window titles and app lists are private: only callers of the session's
//! user that are not in an app sandbox (Flatpak, snap, any other root
//! directory) may call. Unlike GNOME Shell, `org.gnome.shell
//! development-tools` does not let sandboxed apps in
//! (helixdesktop/desktop#337). Nothing here carries pixels or the
//! clipboard; a pick returns only the chosen window's id.
//!
//! The compositor answers [`Query`]s on its own thread (through the screen
//! cast request channel); this side only checks callers, asks, and adds
//! the desktop file each window's app matches.
//!
//! `Watch` subscribes a caller to `WindowChanged(id)`. The signal is sent
//! to each subscriber alone (a unicast signal, with a destination), never
//! broadcast, so a sandboxed app cannot pick it up with a match rule; only
//! callers [`check`] lets in may subscribe, and a subscriber is dropped
//! when it leaves the bus. The compositor looks for changes only while
//! someone watches, and at most every 50 ms (see its `inspect.rs`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::Value as Json;
use futures_util::StreamExt;
use tokio::sync::{mpsc, oneshot};
use zbus::fdo::{self, DBusProxy};
use zbus::message::Header;
use zbus::names::BusName;
use zbus::object_server::SignalEmitter;
use zbus::{interface, Connection};

use crate::screencast::CastRequest;

pub const BUS_NAME: &str = "org.helixdesktop.Windows";
pub const OBJECT_PATH: &str = "/org/helixdesktop/Windows";
/// The interface's version (its `Version` property): 2 added `Watch`,
/// `Unwatch` and `WindowChanged`.
pub const VERSION: u32 = 2;

/// The most windows one subscriber may watch one by one.
const MAX_WATCHED: usize = 256;

/// Where the shell's window pick is (`org.helixdesktop.WindowPick`).
const SHELL: &str = "org.gnome.Shell";
const SHELL_PICK_PATH: &str = "/org/gnome/Shell/Screenshot";
const SHELL_PICK_IFACE: &str = "org.helixdesktop.WindowPick";

/// What is asked of the compositor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum What {
    /// Every window, topmost first (a JSON array of window objects).
    Windows,
    /// One window by id (an object, or null).
    Window(u32),
    /// The window with keyboard focus (an object, or null).
    Active,
    /// The id of the window at a point in layout coordinates (or null).
    At(i32, i32),
    /// The monitors (an array).
    Outputs,
    /// The workspaces (an object).
    Workspaces,
    /// The compositor itself: its X11 window manager, Xwayland's display.
    Compositor,
    /// Someone started watching: note how the watched windows are now, so
    /// what changes after `Watch` returns is told (null).
    Watched,
}

/// A question for the compositor's thread and where its answer goes.
#[derive(Debug)]
pub struct Query {
    pub what: What,
    pub reply: oneshot::Sender<Json>,
}

/// Who is sent `WindowChanged`: by unique bus name, the windows each
/// watches (`None`: every window).
#[derive(Debug, Default)]
pub struct Watchers {
    by_name: BTreeMap<String, Option<BTreeSet<u32>>>,
}

/// [`Watchers`], shared by the D-Bus side and the compositor.
pub type SharedWatchers = Arc<Mutex<Watchers>>;

pub fn lock(shared: &SharedWatchers) -> MutexGuard<'_, Watchers> {
    shared.lock().unwrap_or_else(|e| e.into_inner())
}

impl Watchers {
    /// `name` watches window `id` too (0: every window). False when it
    /// watches too many one by one already.
    pub fn watch(&mut self, name: &str, id: u32) -> bool {
        let entry = self.by_name.entry(name.to_owned()).or_insert_with(|| Some(BTreeSet::new()));
        match (id, entry) {
            (0, entry) => *entry = None,
            (_, None) => {}
            (id, Some(ids)) => {
                if ids.len() >= MAX_WATCHED && !ids.contains(&id) {
                    return false;
                }
                ids.insert(id);
            }
        }
        true
    }

    /// `name` watches nothing any more.
    pub fn unwatch(&mut self, name: &str) {
        self.by_name.remove(name);
    }

    pub fn is_empty(&self) -> bool {
        self.by_name.is_empty()
    }

    /// Whether someone watches every window.
    pub fn every(&self) -> bool {
        self.by_name.values().any(Option::is_none)
    }

    /// The windows watched one by one.
    pub fn ids(&self) -> BTreeSet<u32> {
        self.by_name.values().flatten().flatten().copied().collect()
    }

    /// Whether window `id` is watched.
    pub fn wants(&self, id: u32) -> bool {
        self.by_name.values().any(|ids| ids.as_ref().is_none_or(|ids| ids.contains(&id)))
    }

    /// Who watches window `id`.
    pub fn to(&self, id: u32) -> Vec<String> {
        self.by_name.iter().filter(|(_, ids)| ids.as_ref().is_none_or(|ids| ids.contains(&id))).map(|(name, _)| name.clone()).collect()
    }
}

/// Tell `to` (each alone) that window `id` changed.
pub async fn send_changed(conn: &Connection, id: u32, to: &[String]) -> zbus::Result<()> {
    for name in to {
        let Ok(dest) = BusName::try_from(name.as_str()) else { continue };
        let emitter = SignalEmitter::new(conn, OBJECT_PATH)?.set_destination(dest);
        if let Err(err) = Windows::window_changed(&emitter, id).await {
            tracing::debug!(%err, name, "cannot send WindowChanged");
        }
    }
    Ok(())
}

/// Drop subscribers when they leave the bus.
pub async fn follow_owners(conn: &Connection, watchers: SharedWatchers) -> zbus::Result<tokio::task::JoinHandle<()>> {
    let mut changes = DBusProxy::new(conn).await?.receive_name_owner_changed().await?;
    Ok(tokio::spawn(async move {
        while let Some(signal) = changes.next().await {
            let Ok(args) = signal.args() else { continue };
            let name = args.name().as_str();
            if name.starts_with(':') && args.new_owner().is_none() {
                lock(&watchers).unwatch(name);
            }
        }
    }))
}

/// Whether a caller may look: the session's user, outside an app sandbox.
pub fn allowed(same_user: bool, sandboxed: bool) -> bool {
    same_user && !sandboxed
}

/// The caller of `header`: whether it runs as our user, and whether it is
/// sandboxed (unknown counts as sandboxed).
async fn caller(conn: &Connection, header: &Header<'_>) -> (bool, bool) {
    let Some(sender) = header.sender() else { return (false, true) };
    let Ok(dbus) = DBusProxy::new(conn).await else { return (false, true) };
    let Ok(creds) = dbus.get_connection_credentials(BusName::Unique(sender.to_owned())).await else { return (false, true) };
    // SAFETY: getuid cannot fail.
    let me = unsafe { libc::getuid() };
    let same_user = creds.unix_user_id() == Some(me);
    let sandboxed = match creds.process_id() {
        Some(pid) => {
            let label = creds.linux_security_label().map(|l| String::from_utf8_lossy(l).into_owned());
            crate::client_socket::sandboxed_process(label.as_deref(), Path::new(&format!("/proc/{pid}/root")), Path::new("/"))
        }
        None => true,
    };
    (same_user, sandboxed)
}

/// Refuse callers [`allowed`] does not let in.
pub async fn check(conn: &Connection, header: &Header<'_>) -> fdo::Result<()> {
    let (same_user, sandboxed) = caller(conn, header).await;
    if allowed(same_user, sandboxed) {
        Ok(())
    } else {
        tracing::debug!(same_user, sandboxed, "window inspection refused");
        Err(fdo::Error::AccessDenied("window inspection is only for the session's user, outside an app sandbox".into()))
    }
}

/// Desktop files' ids and `StartupWMClass`es, read at most every
/// [`APPS_FRESH`].
static APPS: Mutex<Option<(Instant, Vec<App>)>> = Mutex::new(None);
/// A desktop file's id and its `StartupWMClass`.
type App = (String, Option<String>);
const APPS_FRESH: Duration = Duration::from_secs(30);

fn installed_apps() -> Vec<(String, Option<String>)> {
    use gio::prelude::*;
    let mut cached = APPS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, apps)) = cached.as_ref().filter(|(read, _)| read.elapsed() < APPS_FRESH) {
        return apps.clone();
    }
    let apps: Vec<(String, Option<String>)> = gio::AppInfo::all()
        .into_iter()
        .filter_map(|info| {
            let id = info.id()?.to_string();
            Some((id, startup_wm_class(&info)))
        })
        .collect();
    *cached = Some((Instant::now(), apps.clone()));
    apps
}

/// A desktop file app's `StartupWMClass`, from the file GIO read it from
/// (as the shell reads it).
fn startup_wm_class(info: &gio::AppInfo) -> Option<String> {
    use gio::prelude::*;
    info.find_property("filename")?;
    let path: Option<String> = info.property("filename");
    let file = gio::glib::KeyFile::new();
    file.load_from_file(path?, gio::glib::KeyFileFlags::NONE).ok()?;
    file.string("Desktop Entry", "StartupWMClass").ok().map(|c| c.to_string())
}

/// The desktop file an app id (Wayland `app_id`, X11 `WM_CLASS`) matches,
/// as the shell matches them (dock, overview): `<id>.desktop` ignoring
/// case, else a desktop file whose `StartupWMClass` is the id.
pub fn match_desktop_file(apps: &[(String, Option<String>)], app_id: &str) -> Option<String> {
    if app_id.is_empty() {
        return None;
    }
    apps.iter()
        .find(|(id, _)| id.strip_suffix(".desktop").unwrap_or(id).eq_ignore_ascii_case(app_id))
        .or_else(|| apps.iter().find(|(_, class)| class.as_deref().is_some_and(|c| c.eq_ignore_ascii_case(app_id))))
        .map(|(id, _)| id.clone())
}

/// Fill in `desktop_file` for one window object, or each of an array.
fn add_desktop_files(value: &mut Json, apps: &[(String, Option<String>)]) {
    let fill = |window: &mut Json| {
        let Some(object) = window.as_object_mut() else { return };
        let matched = object.get("app_id").and_then(Json::as_str).and_then(|id| match_desktop_file(apps, id))
            // An X11 window: its WM_CLASS instance, too.
            .or_else(|| object.get("x11").and_then(|x| x.get("wm_class")).and_then(|c| c.get(0)).and_then(Json::as_str).and_then(|i| match_desktop_file(apps, i)));
        object.insert("desktop_file".into(), matched.map_or(Json::Null, Json::String));
    };
    match value {
        Json::Array(windows) => windows.iter_mut().for_each(fill),
        Json::Object(_) => fill(value),
        _ => {}
    }
}

/// The served object.
pub struct Windows {
    pub compositor: Option<mpsc::UnboundedSender<CastRequest>>,
    /// Who `WindowChanged` goes to.
    pub watchers: SharedWatchers,
}

impl Windows {
    async fn ask(&self, what: What) -> fdo::Result<Json> {
        let compositor = self.compositor.as_ref().ok_or_else(|| fdo::Error::NotSupported("no compositor".into()))?;
        let (reply, answer) = oneshot::channel();
        compositor.send(CastRequest::Inspect(Query { what, reply })).map_err(|_| fdo::Error::Failed("the compositor is gone".into()))?;
        let mut value = answer.await.map_err(|_| fdo::Error::Failed("the compositor did not answer".into()))?;
        if matches!(what, What::Windows | What::Window(_) | What::Active) {
            let apps = tokio::task::spawn_blocking(installed_apps).await.unwrap_or_default();
            add_desktop_files(&mut value, &apps);
        }
        Ok(value)
    }
}

fn text(value: &Json) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "null".into())
}

#[interface(name = "org.helixdesktop.Windows")]
impl Windows {
    /// Every window (managed or not, shown or hidden), topmost first: a
    /// JSON array of window objects.
    async fn list_windows(&self, #[zbus(header)] header: Header<'_>, #[zbus(connection)] conn: &Connection) -> fdo::Result<String> {
        check(conn, &header).await?;
        Ok(text(&self.ask(What::Windows).await?))
    }

    /// Window `id`'s object.
    async fn get_window(&self, id: u32, #[zbus(header)] header: Header<'_>, #[zbus(connection)] conn: &Connection) -> fdo::Result<String> {
        check(conn, &header).await?;
        match self.ask(What::Window(id)).await? {
            Json::Null => Err(fdo::Error::InvalidArgs(format!("no window {id}"))),
            window => Ok(text(&window)),
        }
    }

    /// The object of the window with keyboard focus.
    async fn get_active_window(&self, #[zbus(header)] header: Header<'_>, #[zbus(connection)] conn: &Connection) -> fdo::Result<String> {
        check(conn, &header).await?;
        match self.ask(What::Active).await? {
            Json::Null => Err(fdo::Error::Failed("no window has the keyboard focus".into())),
            window => Ok(text(&window)),
        }
    }

    /// Let the user click or tap a window (the shell's picker; Escape or a
    /// right click cancels): its id.
    async fn pick_window(&self, #[zbus(header)] header: Header<'_>, #[zbus(connection)] conn: &Connection) -> fdo::Result<u32> {
        check(conn, &header).await?;
        let reply = conn.call_method(Some(SHELL), SHELL_PICK_PATH, Some(SHELL_PICK_IFACE), "PickPoint", &()).await.map_err(|err| match err {
            zbus::Error::MethodError(_, Some(message), _) => fdo::Error::Failed(message),
            err => {
                tracing::info!(%err, "the shell cannot pick a window");
                fdo::Error::NotSupported("the shell cannot pick a window".into())
            }
        })?;
        let (x, y): (i32, i32) = reply.body().deserialize().map_err(|e| fdo::Error::Failed(e.to_string()))?;
        match self.ask(What::At(x, y)).await?.as_u64() {
            Some(id) => Ok(id as u32),
            None => Err(fdo::Error::Failed(format!("no window at {x},{y}"))),
        }
    }

    /// The monitors: a JSON array.
    async fn list_outputs(&self, #[zbus(header)] header: Header<'_>, #[zbus(connection)] conn: &Connection) -> fdo::Result<String> {
        check(conn, &header).await?;
        Ok(text(&self.ask(What::Outputs).await?))
    }

    /// The workspaces: a JSON object.
    async fn list_workspaces(&self, #[zbus(header)] header: Header<'_>, #[zbus(connection)] conn: &Connection) -> fdo::Result<String> {
        check(conn, &header).await?;
        Ok(text(&self.ask(What::Workspaces).await?))
    }

    /// The compositor: which X11 window manager runs Xwayland's windows,
    /// Xwayland's display. A JSON object.
    async fn get_compositor(&self, #[zbus(header)] header: Header<'_>, #[zbus(connection)] conn: &Connection) -> fdo::Result<String> {
        check(conn, &header).await?;
        Ok(text(&self.ask(What::Compositor).await?))
    }

    /// Be sent `WindowChanged(id)` when window `id` changes (0: when any
    /// window changes, appears or goes away), until `Unwatch` or until
    /// leaving the bus. The signal goes to the caller alone.
    async fn watch(&self, id: u32, #[zbus(header)] header: Header<'_>, #[zbus(connection)] conn: &Connection) -> fdo::Result<()> {
        check(conn, &header).await?;
        let sender = header.sender().ok_or_else(|| fdo::Error::AccessDenied("no sender".into()))?.to_owned();
        if !lock(&self.watchers).watch(sender.as_str(), id) {
            return Err(fdo::Error::LimitsExceeded(format!("watching {MAX_WATCHED} windows already (0 watches every window)")));
        }
        // It may have left before it was added (no NameOwnerChanged then).
        let gone = match DBusProxy::new(conn).await {
            Ok(dbus) => !dbus.name_has_owner(BusName::Unique(sender.clone())).await.unwrap_or(false),
            Err(_) => false,
        };
        if gone {
            lock(&self.watchers).unwatch(sender.as_str());
            return Ok(());
        }
        self.ask(What::Watched).await.map(drop)
    }

    /// Stop `Watch`ing.
    async fn unwatch(&self, #[zbus(header)] header: Header<'_>) {
        if let Some(sender) = header.sender() {
            lock(&self.watchers).unwatch(sender.as_str());
        }
    }

    /// Window `id` changed (or appeared, or went away), apart from what
    /// changes all the time (commit counts, how long ago things happened).
    /// Sent only to `Watch`ers of it, each alone, at most every 50 ms per
    /// window.
    #[zbus(signal)]
    pub async fn window_changed(emitter: &SignalEmitter<'_>, id: u32) -> zbus::Result<()>;

    #[zbus(property)]
    fn version(&self) -> u32 {
        VERSION
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn who_may_look() {
        // The user's own unsandboxed tools.
        assert!(allowed(true, false));
        // A sandboxed app never, whatever org.gnome.shell development-tools says.
        assert!(!allowed(true, true));
        // Another user never.
        assert!(!allowed(false, false));
        assert!(!allowed(false, true));
    }

    #[test]
    fn watchers() {
        let mut w = Watchers::default();
        assert!(w.is_empty() && !w.wants(1));
        assert!(w.watch(":1.5", 7));
        assert!(w.watch(":1.5", 8));
        assert!(w.wants(7) && w.wants(8) && !w.wants(9) && !w.every());
        assert!(w.watch(":1.6", 0));
        assert!(w.every() && w.wants(9));
        assert_eq!(w.to(7), vec![":1.5".to_owned(), ":1.6".to_owned()]);
        assert_eq!(w.to(9), vec![":1.6".to_owned()]);
        assert_eq!(w.ids().into_iter().collect::<Vec<_>>(), vec![7, 8]);
        // Watching every window, a window more changes nothing.
        assert!(w.watch(":1.6", 3));
        assert!(w.every());
        w.unwatch(":1.6");
        assert!(w.to(9).is_empty());
        w.unwatch(":1.5");
        assert!(w.is_empty());
        // One by one, only so many.
        for id in 1..=MAX_WATCHED as u32 {
            assert!(w.watch(":1.7", id));
        }
        assert!(!w.watch(":1.7", 100_000));
        assert!(w.watch(":1.7", 1), "already watched");
    }

    #[test]
    fn desktop_files_match_as_the_shell_matches_them() {
        let apps = vec![
            ("org.gnome.Nautilus.desktop".to_owned(), None),
            ("brave-browser.desktop".to_owned(), Some("brave-browser".to_owned())),
            ("org.example.Tool.desktop".to_owned(), Some("xtool".to_owned())),
        ];
        assert_eq!(match_desktop_file(&apps, "org.gnome.nautilus").as_deref(), Some("org.gnome.Nautilus.desktop"));
        assert_eq!(match_desktop_file(&apps, "Brave-browser").as_deref(), Some("brave-browser.desktop"));
        assert_eq!(match_desktop_file(&apps, "XTool").as_deref(), Some("org.example.Tool.desktop"));
        assert_eq!(match_desktop_file(&apps, "unknown"), None);
        assert_eq!(match_desktop_file(&apps, ""), None);
        let mut window = serde_json::json!({ "app_id": "Unknown", "x11": { "wm_class": ["xtool", "Unknown"] } });
        add_desktop_files(&mut window, &apps);
        assert_eq!(window["desktop_file"], "org.example.Tool.desktop", "the WM_CLASS instance matched");
    }
}
