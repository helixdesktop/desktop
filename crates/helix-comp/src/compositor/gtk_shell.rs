//! `gtk_shell1`, GNOME's own protocol, in the part GTK uses with Helix
//! (helixdesktop/spec `contracts/wayland/README.md`, "GTK shell").
//!
//! GTK 3 has no other way to say a dialog is modal
//! (`gtk_surface1.set_modal`; GTK 4 uses `xdg_dialog_v1` when it is
//! there), and Helix needs that to send focus meant for a window to its
//! modal dialog, as mutter does. Version 7: title bar gestures
//! (`titlebar_gesture`, version 5: GTK then leaves double, middle and
//! right clicks on its own title bars to the compositor, which does what
//! `action-*-click-titlebar` say, as on Helix's title bars), surface
//! offsets (version 6, `wl_surface.offset`) and the accessibility names
//! (`set_a11y_properties`, version 7) that
//! `org.freedesktop.a11y.PointerLocator` reports for a window. Nothing
//! else changes for GTK while `xdg_activation_v1` is offered (GTK then
//! activates with tokens, not `present` or `request_focus`).
//! `notify_launch` is how the shell says a token is a launch's (the busy
//! pointer, `launches.rs`), and `set_startup_id` ends that launch, as in
//! mutter.

use std::sync::atomic::{AtomicBool, Ordering};

use helix_protocols::gtk_shell_server::{gtk_shell1, gtk_surface1};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{backend::ClientId, Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, Weak};
use smithay::wayland::xdg_activation::XdgActivationToken;

use super::request_log::{self, Ignored, Outcome, Request};
use super::Helix;

/// The version offered (see the module documentation).
pub const VERSION: u32 = 7;

/// A surface's accessibility names (`set_a11y_properties`): its app's
/// name on the accessibility bus and its toplevel's object path.
#[derive(Debug, Clone, Default)]
pub struct A11yProperties(pub Option<(String, String)>);

/// The accessibility names `surface`'s client gave it, if any.
pub fn a11y_properties(surface: &WlSurface) -> Option<(String, String)> {
    smithay::wayland::compositor::with_states(surface, |states| {
        states.data_map.get::<std::sync::Mutex<A11yProperties>>().and_then(|p| p.lock().ok().and_then(|p| p.0.clone()))
    })
}

/// A `gtk_surface1`'s surface.
pub struct GtkSurfaceData {
    surface: Weak<WlSurface>,
    /// Whether this object made it modal.
    modal: AtomicBool,
}

pub fn create_global(dh: &DisplayHandle) {
    dh.create_global::<Helix, gtk_shell1::GtkShell1, ()>(VERSION, ());
}

impl GlobalDispatch<gtk_shell1::GtkShell1, ()> for Helix {
    fn bind(_: &mut Self, _: &DisplayHandle, _: &Client, resource: New<gtk_shell1::GtkShell1>, _: &(), init: &mut DataInit<'_, Self>) {
        // No global app menu, menu bar or desktop icons.
        init.init(resource, ()).capabilities(0);
    }
}

impl Dispatch<gtk_shell1::GtkShell1, ()> for Helix {
    fn request(state: &mut Self, client: &Client, _: &gtk_shell1::GtkShell1, request: gtk_shell1::Request, _: &(), _: &DisplayHandle, init: &mut DataInit<'_, Self>) {
        match request {
            gtk_shell1::Request::GetGtkSurface { gtk_surface, surface } => {
                init.init(gtk_surface, GtkSurfaceData { surface: surface.downgrade(), modal: AtomicBool::new(false) });
            }
            gtk_shell1::Request::SystemBell { surface } => {
                let surface = surface.and_then(|s| s.data::<GtkSurfaceData>().and_then(|d| d.surface.upgrade().ok()));
                state.ring_bell(surface.as_ref());
            }
            // A launch with this startup id (an activation token, from
            // the shell) started: the busy pointer shows until it ends
            // (`launches.rs`). As in mutter, any client may say so; the
            // client is told when it ends (its window list, if it has one).
            gtk_shell1::Request::NotifyLaunch { startup_id } => {
                let app = state.activation_state.data_for_token(&XdgActivationToken::from(startup_id.clone())).and_then(|d| d.app_id.clone());
                state.launch_started(&startup_id, app.as_deref(), Some(client.id()));
            }
            // The app's window is up for this launch (mutter completes the
            // launch). Focus comes with xdg_activation_v1 tokens.
            gtk_shell1::Request::SetStartupId { startup_id: Some(id) } => state.launch_ended(&id, super::launches::LaunchEnd::Used),
            _ => {}
        }
    }
}

impl Dispatch<gtk_surface1::GtkSurface1, GtkSurfaceData> for Helix {
    fn request(state: &mut Self, _: &Client, _: &gtk_surface1::GtkSurface1, request: gtk_surface1::Request, data: &GtkSurfaceData, _: &DisplayHandle, _: &mut DataInit<'_, Self>) {
        let Ok(surface) = data.surface.upgrade() else { return };
        match request {
            gtk_surface1::Request::SetModal | gtk_surface1::Request::UnsetModal => {
                let modal = matches!(request, gtk_surface1::Request::SetModal);
                data.modal.store(modal, Ordering::Relaxed);
                state.set_modal(&surface, modal);
                request_log::note(&surface, if modal { Request::GtkSetModal } else { Request::GtkUnsetModal }, Outcome::Applied);
            }
            // An activation without a token: the window wants attention
            // instead of taking focus, unless its app has the focused
            // window.
            gtk_surface1::Request::Present { .. } => {
                let activated = state.activate_with_token(None, &surface, "gtk_surface1.present");
                request_log::note(&surface, Request::GtkPresent, activated.map_or(Outcome::Ignored(Ignored::NoWindow), Outcome::Activation));
            }
            // The startup id is an activation token (GTK passes on the
            // XDG_ACTIVATION_TOKEN it was started with).
            gtk_surface1::Request::RequestFocus { startup_id } => {
                let activated = state.activate_with_token(startup_id.as_deref(), &surface, "gtk_surface1.request_focus");
                request_log::note(&surface, Request::GtkRequestFocus { startup_id: startup_id.is_some() }, activated.map_or(Outcome::Ignored(Ignored::NoWindow), Outcome::Activation));
            }
            gtk_surface1::Request::TitlebarGesture { gesture, .. } => {
                let gesture = match gesture {
                    smithay::reexports::wayland_server::WEnum::Value(g) => g as u32,
                    smithay::reexports::wayland_server::WEnum::Unknown(g) => g,
                };
                let outcome = match state.window_for_surface(&surface) {
                    Some(_) if !(1..=3).contains(&gesture) => Outcome::Ignored(Ignored::UnknownGesture),
                    Some(window) => {
                        state.titlebar_gesture(&window, gesture);
                        Outcome::Granted
                    }
                    None => Outcome::Ignored(Ignored::NoWindow),
                };
                request_log::note(&surface, Request::GtkTitlebarGesture { gesture }, outcome);
            }
            gtk_surface1::Request::SetA11yProperties { a11y_dbus_name, toplevel_object_path } => {
                smithay::wayland::compositor::with_states(&surface, |states| {
                    states.data_map.insert_if_missing_threadsafe(|| std::sync::Mutex::new(A11yProperties::default()));
                    if let Some(Ok(mut p)) = states.data_map.get::<std::sync::Mutex<A11yProperties>>().map(|p| p.lock()) {
                        p.0 = Some((a11y_dbus_name, toplevel_object_path));
                    }
                });
            }
            // App menu paths: nothing uses them.
            _ => {}
        }
    }

    fn destroyed(state: &mut Self, _: ClientId, _: &gtk_surface1::GtkSurface1, data: &GtkSurfaceData) {
        // Modal was that object's state.
        if let (true, Ok(surface)) = (data.modal.load(Ordering::Relaxed), data.surface.upgrade()) {
            state.set_modal(&surface, false);
        }
    }
}
