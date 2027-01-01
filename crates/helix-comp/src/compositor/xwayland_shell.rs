//! `xwayland_shell_v1`, only for Xwayland: how it says which X11 window a
//! Wayland surface shows (helixdesktop/desktop#191). Each surface gets the
//! `xwayland_shell` role, and the serial it sets (`set_serial`) is cached
//! state, applied on its next commit; Helix's window manager pairs the
//! surface with the window that was given the same serial
//! (`xwm::pairing`, `Helix::helix_xwm_commit`).
//!
//! Smithay's global for it works only with Smithay's window manager,
//! which Helix no longer has; this one keeps the same role and cached
//! state.

use smithay::reexports::wayland_protocols::xwayland::shell::v1::server::{
    xwayland_shell_v1::{self, XwaylandShellV1},
    xwayland_surface_v1::{self, XwaylandSurfaceV1},
};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource};
use smithay::wayland::compositor;
use smithay::wayland::xwayland_shell::{XWaylandShellCachedState, XWAYLAND_SHELL_ROLE};
use smithay::xwayland::XWaylandClientData;

use super::Helix;

const VERSION: u32 = 1;

/// Offer `xwayland_shell_v1` (Xwayland alone sees it).
pub fn create_global(dh: &DisplayHandle) {
    dh.create_global::<Helix, XwaylandShellV1, ()>(VERSION, ());
}

/// An `xwayland_surface_v1`'s surface.
pub struct XSurfaceData {
    surface: WlSurface,
}

impl GlobalDispatch<XwaylandShellV1, ()> for Helix {
    fn bind(_: &mut Self, _: &DisplayHandle, _: &Client, resource: New<XwaylandShellV1>, _: &(), init: &mut DataInit<'_, Self>) {
        init.init(resource, ());
    }

    fn can_view(client: Client, _: &()) -> bool {
        client.get_data::<XWaylandClientData>().is_some()
    }
}

impl Dispatch<XwaylandShellV1, ()> for Helix {
    fn request(_: &mut Self, _: &Client, shell: &XwaylandShellV1, request: xwayland_shell_v1::Request, _: &(), _: &DisplayHandle, init: &mut DataInit<'_, Self>) {
        match request {
            xwayland_shell_v1::Request::GetXwaylandSurface { id, surface } => {
                if compositor::give_role(&surface, XWAYLAND_SHELL_ROLE).is_err() {
                    shell.post_error(xwayland_shell_v1::Error::Role, "the surface already has a role");
                    return;
                }
                init.init(id, XSurfaceData { surface });
            }
            // What it made stays.
            xwayland_shell_v1::Request::Destroy => {}
            _ => {}
        }
    }
}

impl Dispatch<XwaylandSurfaceV1, XSurfaceData> for Helix {
    fn request(_: &mut Self, _: &Client, _: &XwaylandSurfaceV1, request: xwayland_surface_v1::Request, data: &XSurfaceData, _: &DisplayHandle, _: &mut DataInit<'_, Self>) {
        match request {
            xwayland_surface_v1::Request::SetSerial { serial_lo, serial_hi } => {
                let serial = u64::from(serial_lo) | (u64::from(serial_hi) << 32);
                compositor::with_states(&data.surface, |states| {
                    states.cached_state.get::<XWaylandShellCachedState>().pending().serial = Some(serial);
                });
            }
            // A pairing already made stays.
            xwayland_surface_v1::Request::Destroy => {}
            _ => {}
        }
    }
}
