//! `org.gnome.Shell.Introspect` (helixdesktop/spec
//! `contracts/dbus/org.gnome.Shell.Introspect.md`): GNOME Shell's view of
//! the running apps and their windows, for tools written against GNOME
//! (screen sharing and remote desktop tools, window pickers). Helix
//! answers from the compositor's `org.helixdesktop.Windows` (the same
//! windows `helixctl` shows), to callers of the user that are not in an
//! app sandbox. Unlike GNOME Shell, `org.gnome.shell development-tools`
//! does not let sandboxed apps in (helixdesktop/desktop#337).

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use serde_json::Value as Json;
use zbus::fdo;
use zbus::message::Header;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{OwnedValue, Value};
use zbus::{interface, Connection};

/// GNOME Shell owns this name for it (xdg-desktop-portal-gnome asks there).
pub const BUS_NAME: &str = "org.gnome.Shell.Introspect";
pub const OBJECT_PATH: &str = "/org/gnome/Shell/Introspect";
/// GNOME Shell's `INTROSPECT_DBUS_API_VERSION`.
pub const VERSION: u32 = 3;

const WINDOWS_BUS: &str = "org.helixdesktop.Windows";
const WINDOWS_PATH: &str = "/org/helixdesktop/Windows";
const WINDOWS_IFACE: &str = "org.helixdesktop.Windows";
/// The seat GNOME names for the focused app (`active-on-seats`).
const SEAT: &str = "seat0";

/// The served object; `conn` is the shell's connection, set once built.
#[derive(Default, Clone)]
pub struct Introspect {
    pub conn: Arc<OnceLock<Connection>>,
}

async fn refuse_unless_allowed(conn: &Connection, header: &Header<'_>) -> fdo::Result<()> {
    if crate::caller::may_introspect(conn, header).await {
        Ok(())
    } else {
        Err(fdo::Error::AccessDenied(format!("{} is not allowed", header.member().map(|m| m.to_string()).unwrap_or_default())))
    }
}

/// Ask the compositor (`org.helixdesktop.Windows`) for `method`'s JSON.
async fn ask(conn: &Connection, method: &str) -> fdo::Result<Json> {
    let reply = conn
        .call_method(Some(WINDOWS_BUS), WINDOWS_PATH, Some(WINDOWS_IFACE), method, &())
        .await
        .map_err(|e| fdo::Error::Failed(format!("the compositor cannot tell: {e}")))?;
    let text: String = reply.body().deserialize().map_err(|e| fdo::Error::Failed(e.to_string()))?;
    serde_json::from_str(&text).map_err(|e| fdo::Error::Failed(e.to_string()))
}

fn owned(value: Value<'_>) -> OwnedValue {
    OwnedValue::try_from(value).unwrap_or_else(|_| OwnedValue::from(0u32))
}

/// The app id GNOME gives a window: its desktop file's id, else
/// `window:<id>` (as GNOME names windows of no known app).
fn app_id(window: &Json) -> String {
    match window["desktop_file"].as_str() {
        Some(id) => id.to_owned(),
        None => format!("window:{}", window["id"].as_u64().unwrap_or(0)),
    }
}

/// The windows GNOME lists: those of apps (the shell's window list).
fn app_windows(windows: &Json) -> impl Iterator<Item = &Json> {
    windows.as_array().into_iter().flatten().filter(|w| w["listed"].as_bool() == Some(true))
}

/// `GetWindows`' answer from the compositor's window objects.
pub fn windows_reply(windows: &Json) -> HashMap<u64, HashMap<String, OwnedValue>> {
    app_windows(windows)
        .filter_map(|w| {
            let id = w["id"].as_u64()?;
            let x11 = w["kind"].as_str() == Some("x11");
            let mut props = HashMap::new();
            props.insert("app-id".to_owned(), owned(Value::from(app_id(w))));
            props.insert("client-type".to_owned(), owned(Value::from(u32::from(x11))));
            props.insert("is-hidden".to_owned(), owned(Value::from(w["shown"].as_bool() != Some(true))));
            props.insert("has-focus".to_owned(), owned(Value::from(w["focused"].as_bool() == Some(true))));
            let dimension = |key: &str| w["geometry"][key].as_u64().unwrap_or(0).min(u64::from(u32::MAX)) as u32;
            props.insert("width".to_owned(), owned(Value::from(dimension("width"))));
            props.insert("height".to_owned(), owned(Value::from(dimension("height"))));
            if let Some(title) = w["title"].as_str().filter(|t| !t.is_empty()) {
                props.insert("title".to_owned(), owned(Value::from(title.to_owned())));
            }
            // X11: WM_CLASS's class; Wayland: the app id (as mutter's
            // `get_wm_class`).
            let class = if x11 { w["x11"]["wm_class"][1].as_str() } else { w["app_id"].as_str() };
            if let Some(class) = class.filter(|c| !c.is_empty()) {
                props.insert("wm-class".to_owned(), owned(Value::from(class.to_owned())));
            }
            // A Flatpak's app id or a snap's name (as mutter's
            // `get_sandboxed_app_id`); left out outside a sandbox.
            if let Some(app) = w["sandboxed_app_id"].as_str().filter(|a| !a.is_empty()) {
                props.insert("sandboxed-app-id".to_owned(), owned(Value::from(app.to_owned())));
            }
            Some((id, props))
        })
        .collect()
}

/// `GetRunningApplications`' answer: the apps with windows, the focused
/// one active on the seat.
pub fn apps_reply(windows: &Json) -> HashMap<String, HashMap<String, OwnedValue>> {
    let mut apps: HashMap<String, HashMap<String, OwnedValue>> = HashMap::new();
    for w in app_windows(windows) {
        let entry = apps.entry(app_id(w)).or_default();
        if w["focused"].as_bool() == Some(true) {
            entry.insert("active-on-seats".to_owned(), owned(Value::from(vec![SEAT.to_owned()])));
        }
    }
    apps
}

#[interface(name = "org.gnome.Shell.Introspect")]
impl Introspect {
    async fn get_running_applications(&self, #[zbus(header)] header: Header<'_>, #[zbus(connection)] conn: &Connection) -> fdo::Result<HashMap<String, HashMap<String, OwnedValue>>> {
        refuse_unless_allowed(conn, &header).await?;
        Ok(apps_reply(&ask(conn, "ListWindows").await?))
    }

    async fn get_windows(&self, #[zbus(header)] header: Header<'_>, #[zbus(connection)] conn: &Connection) -> fdo::Result<HashMap<u64, HashMap<String, OwnedValue>>> {
        refuse_unless_allowed(conn, &header).await?;
        Ok(windows_reply(&ask(conn, "ListWindows").await?))
    }

    #[zbus(signal)]
    pub async fn running_applications_changed(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    pub async fn windows_changed(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

    /// `org.gnome.desktop.interface enable-animations`.
    #[zbus(property)]
    async fn animations_enabled(&self) -> bool {
        tokio::task::spawn_blocking(|| helix_settings::Schema::open("org.gnome.desktop.interface").get_or("enable-animations", true)).await.unwrap_or(true)
    }

    /// The size of the area all monitors span.
    #[zbus(property)]
    async fn screen_size(&self) -> (i32, i32) {
        let Some(conn) = self.conn.get() else { return (0, 0) };
        let Ok(outputs) = ask(conn, "ListOutputs").await else { return (0, 0) };
        let (mut right, mut bottom) = (0i64, 0i64);
        for g in outputs.as_array().into_iter().flatten().map(|o| &o["geometry"]) {
            right = right.max(g["x"].as_i64().unwrap_or(0) + g["width"].as_i64().unwrap_or(0));
            bottom = bottom.max(g["y"].as_i64().unwrap_or(0) + g["height"].as_i64().unwrap_or(0));
        }
        (right.clamp(0, i64::from(i32::MAX)) as i32, bottom.clamp(0, i64::from(i32::MAX)) as i32)
    }

    #[zbus(property(emits_changed_signal = "false"), name = "version")]
    fn version(&self) -> u32 {
        VERSION
    }
}

/// Tell `org.gnome.Shell.Introspect`'s listeners the windows changed, and
/// (`apps`) the running apps too.
pub async fn changed(conn: &Connection, apps: bool) {
    let Ok(emitter) = SignalEmitter::new(conn, OBJECT_PATH) else { return };
    let _ = Introspect::windows_changed(&emitter).await;
    if apps {
        let _ = Introspect::running_applications_changed(&emitter).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gnome_window_and_app_maps() {
        let windows = serde_json::json!([
            { "id": 3, "listed": true, "kind": "wayland", "app_id": "org.gnome.Nautilus", "desktop_file": "org.gnome.Nautilus.desktop",
              "title": "Home", "shown": true, "focused": true, "geometry": { "x": 0, "y": 0, "width": 800, "height": 600 }, "sandboxed_app_id": null },
            { "id": 6, "listed": true, "kind": "wayland", "app_id": "org.example.Flat", "desktop_file": "org.example.Flat.desktop", "sandboxed_app_id": "org.example.Flat",
              "title": "Flat", "shown": true, "focused": false, "geometry": { "x": 0, "y": 0, "width": 300, "height": 200 } },
            { "id": 4, "listed": true, "kind": "x11", "app_id": "XTerm", "desktop_file": null, "title": "",
              "shown": false, "focused": false, "geometry": { "x": 0, "y": 0, "width": 484, "height": 316 }, "x11": { "wm_class": ["xterm", "XTerm"] } },
            { "id": 5, "listed": false, "kind": "x11", "app_id": "XTerm", "title": "menu", "shown": true, "focused": false }
        ]);
        let reply = windows_reply(&windows);
        assert_eq!(reply.len(), 3, "override-redirect and other unlisted windows are left out");
        let get = |id: u64, key: &str| reply[&id].get(key).map(|v| Value::from(v.try_clone().unwrap()));
        assert_eq!(get(6, "sandboxed-app-id"), Some(Value::from("org.example.Flat")));
        assert_eq!(get(3, "sandboxed-app-id"), None, "not sandboxed: left out, as GNOME does");
        assert_eq!(get(4, "sandboxed-app-id"), None);
        assert_eq!(get(3, "app-id"), Some(Value::from("org.gnome.Nautilus.desktop")));
        assert_eq!(get(3, "client-type"), Some(Value::from(0u32)));
        assert_eq!(get(3, "has-focus"), Some(Value::from(true)));
        assert_eq!(get(3, "is-hidden"), Some(Value::from(false)));
        assert_eq!(get(3, "width"), Some(Value::from(800u32)));
        assert_eq!(get(3, "wm-class"), Some(Value::from("org.gnome.Nautilus")));
        assert_eq!(get(4, "app-id"), Some(Value::from("window:4")));
        assert_eq!(get(4, "client-type"), Some(Value::from(1u32)));
        assert_eq!(get(4, "is-hidden"), Some(Value::from(true)));
        assert_eq!(get(4, "title"), None, "no title: left out, as GNOME does");
        assert_eq!(get(4, "wm-class"), Some(Value::from("XTerm")));
        let apps = apps_reply(&windows);
        assert_eq!(apps.len(), 3);
        assert!(apps["org.gnome.Nautilus.desktop"].contains_key("active-on-seats"));
        assert!(apps["window:4"].is_empty());
    }
}
