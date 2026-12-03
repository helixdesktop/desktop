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
//! directory) may call, or any of the user's callers while
//! `org.gnome.shell development-tools` is true (as GNOME Shell gates its
//! `org.gnome.Shell.Introspect`). Nothing here carries pixels or the
//! clipboard; a pick returns only the chosen window's id.
//!
//! The compositor answers [`Query`]s on its own thread (through the screen
//! cast request channel); this side only checks callers, asks, and adds
//! the desktop file each window's app matches.

use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::Value as Json;
use tokio::sync::{mpsc, oneshot};
use zbus::fdo::{self, DBusProxy};
use zbus::message::Header;
use zbus::names::BusName;
use zbus::{interface, Connection};

use crate::screencast::CastRequest;

pub const BUS_NAME: &str = "org.helixdesktop.Windows";
pub const OBJECT_PATH: &str = "/org/helixdesktop/Windows";
/// The interface's version (its `Version` property).
pub const VERSION: u32 = 1;

/// Where the shell's window pick is (`org.helixdesktop.WindowPick`).
const SHELL: &str = "org.gnome.Shell";
const SHELL_PICK_PATH: &str = "/org/gnome/Shell/Screenshot";
const SHELL_PICK_IFACE: &str = "org.helixdesktop.WindowPick";

/// The GNOME setting that also lets sandboxed callers in.
pub const DEVELOPMENT_TOOLS: (&str, &str) = ("org.gnome.shell", "development-tools");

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
}

/// A question for the compositor's thread and where its answer goes.
#[derive(Debug)]
pub struct Query {
    pub what: What,
    pub reply: oneshot::Sender<Json>,
}

/// Whether a caller may look: `same_user` (the session's user), and either
/// not `sandboxed` or `development_tools` on.
pub fn allowed(same_user: bool, sandboxed: bool, development_tools: bool) -> bool {
    same_user && (!sandboxed || development_tools)
}

/// `org.gnome.shell development-tools` (false without GNOME's schema).
pub fn development_tools() -> bool {
    let schema = helix_settings::Schema::open(DEVELOPMENT_TOOLS.0);
    schema.has(DEVELOPMENT_TOOLS.1) && schema.get_or(DEVELOPMENT_TOOLS.1, false)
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
    let tools = sandboxed && same_user && tokio::task::spawn_blocking(development_tools).await.unwrap_or(false);
    if allowed(same_user, sandboxed, tools) {
        Ok(())
    } else {
        tracing::debug!(same_user, sandboxed, "window inspection refused");
        Err(fdo::Error::AccessDenied("window inspection is only for unsandboxed callers (or with org.gnome.shell development-tools on)".into()))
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
        assert!(allowed(true, false, false));
        // A sandboxed app only while development tools are on.
        assert!(!allowed(true, true, false));
        assert!(allowed(true, true, true));
        // Another user never.
        assert!(!allowed(false, false, false));
        assert!(!allowed(false, false, true));
        assert!(!allowed(false, true, true));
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
