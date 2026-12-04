//! The compositor's side of `org.helixdesktop.Windows` (`helixctl`,
//! helixdesktop/desktop#314): each window described as JSON, with what
//! its client asked for (Wayland requests, X11 properties) and what Helix
//! decided (geometry, frame, workspace, which moves are allowed and why).
//! The JSON is the interface's stable output (helixdesktop/spec
//! `contracts/dbus/org.helixdesktop.Windows.md`): keys are only added.
//!
//! Everything here reads state the compositor already has; nothing waits
//! for a client or the X server (#249). Window titles are in the answers
//! (the D-Bus side lets only trusted callers ask); pixels and the
//! clipboard never are.
//!
//! With `RUST_LOG=helix_comp::windows=debug` each window's object is also
//! logged when it is mapped, so a log shows what an app asked for.
//!
//! While someone `Watch`es (helixdesktop/desktop#336), every 50 ms the
//! watched windows' objects are compared, without what changes all the
//! time, with what they were, and their watchers are told of those that
//! changed: at most 20 signals a second per window, and no work while
//! nobody watches. A window's state has many sources (its client's
//! requests, X11 properties, and Helix's own moves, focus, stacking and
//! workspaces); comparing what is shown catches all of them, where
//! counters bumped at each would miss any one forgotten.

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::time::{Duration, Instant};

use helix_comp::windows::{Query, What};
use serde_json::{json, Value as Json};
use smithay::desktop::PopupManager;
use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel;
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::Resource;
use smithay::utils::{IsAlive, Logical, Rectangle, Size};
use smithay::wayland::compositor::{with_states, with_surface_tree_downward, SurfaceAttributes, TraversalAction};
use smithay::wayland::shell::xdg::{SurfaceCachedState, ToplevelState, XdgToplevelSurfaceData};
use smithay::xwayland::xwm::WmWindowType;

use super::window::{Window, X11Window};
use super::wm::Takeover;
use super::{ClientState, Helix};

/// The log target of the map-time logging.
pub const LOG_TARGET: &str = "helix_comp::windows";

/// How many activations are kept per window.
const ACTIVATIONS_KEPT: usize = 8;

/// What only `helixctl` needs remembered: recent activations, and what
/// watched windows looked like.
#[derive(Debug, Default)]
pub struct InspectState {
    /// (window, when, how it was asked for, what came of it), oldest first.
    activations: Vec<(Window, Instant, &'static str, String)>,
    /// Each watched window's [`fingerprint`], as last looked at.
    fingerprints: HashMap<u32, u64>,
    /// The windows there were when last looked (none: nobody watched).
    seen: Option<HashSet<u32>>,
}

/// Keys that change all the time: left out of what watchers are told of
/// (as `helixctl --watch` leaves them out unless `--all`).
fn busy(key: &str) -> bool {
    key.ends_with("ms_ago") || key == "commits" || key == "frame_callbacks_pending"
}

/// A window object without its [`busy`] keys, hashed.
fn fingerprint(window: &Json) -> u64 {
    fn walk(value: &Json, hasher: &mut std::collections::hash_map::DefaultHasher) {
        match value {
            Json::Object(map) => {
                for (key, v) in map.iter().filter(|(key, _)| !busy(key)) {
                    key.hash(hasher);
                    walk(v, hasher);
                }
                '}'.hash(hasher);
            }
            Json::Array(items) => {
                items.iter().for_each(|item| walk(item, hasher));
                ']'.hash(hasher);
            }
            other => other.to_string().hash(hasher),
        }
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    walk(window, &mut hasher);
    hasher.finish()
}

fn rect(r: Rectangle<i32, Logical>) -> Json {
    json!({ "x": r.loc.x, "y": r.loc.y, "width": r.size.w, "height": r.size.h })
}

fn size(s: Size<i32, Logical>) -> Json {
    json!([s.w, s.h])
}

/// A size hint: none when 0×0.
fn hint(s: Size<i32, Logical>) -> Json {
    if s.w <= 0 && s.h <= 0 {
        Json::Null
    } else {
        size(s)
    }
}

fn xid(id: u32) -> String {
    format!("{id:#x}")
}

fn ms_since(t: Instant) -> u64 {
    t.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
}

/// An `xdg_toplevel` state's name in the protocol.
fn state_name(state: &xdg_toplevel::State) -> String {
    use xdg_toplevel::State as S;
    match state {
        S::Maximized => "maximized".into(),
        S::Fullscreen => "fullscreen".into(),
        S::Resizing => "resizing".into(),
        S::Activated => "activated".into(),
        S::TiledLeft => "tiled_left".into(),
        S::TiledRight => "tiled_right".into(),
        S::TiledTop => "tiled_top".into(),
        S::TiledBottom => "tiled_bottom".into(),
        S::Suspended => "suspended".into(),
        other => format!("{other:?}").to_lowercase(),
    }
}

/// The `xdg_toplevel` states in `set`.
fn states_of(set: &smithay::wayland::shell::xdg::ToplevelStateSet) -> Vec<String> {
    use xdg_toplevel::State as S;
    [S::Maximized, S::Fullscreen, S::Resizing, S::Activated, S::TiledLeft, S::TiledRight, S::TiledTop, S::TiledBottom, S::Suspended]
        .into_iter()
        .filter(|s| set.contains(*s))
        .map(|s| state_name(&s))
        .collect()
}

fn toplevel_state(state: &ToplevelState) -> Json {
    json!({
        "size": state.size.map(size),
        "bounds": state.bounds.map(size),
        "states": states_of(&state.states),
    })
}

/// `_NET_WM_WINDOW_TYPE_*` for Smithay's type.
fn window_type_atom(kind: WmWindowType) -> &'static str {
    match kind {
        WmWindowType::Combo => "_NET_WM_WINDOW_TYPE_COMBO",
        WmWindowType::Desktop => "_NET_WM_WINDOW_TYPE_DESKTOP",
        WmWindowType::Dialog => "_NET_WM_WINDOW_TYPE_DIALOG",
        WmWindowType::Dnd => "_NET_WM_WINDOW_TYPE_DND",
        WmWindowType::Dock => "_NET_WM_WINDOW_TYPE_DOCK",
        WmWindowType::DropdownMenu => "_NET_WM_WINDOW_TYPE_DROPDOWN_MENU",
        WmWindowType::Menu => "_NET_WM_WINDOW_TYPE_MENU",
        WmWindowType::Normal => "_NET_WM_WINDOW_TYPE_NORMAL",
        WmWindowType::Notification => "_NET_WM_WINDOW_TYPE_NOTIFICATION",
        WmWindowType::PopupMenu => "_NET_WM_WINDOW_TYPE_POPUP_MENU",
        WmWindowType::Splash => "_NET_WM_WINDOW_TYPE_SPLASH",
        WmWindowType::Toolbar => "_NET_WM_WINDOW_TYPE_TOOLBAR",
        WmWindowType::Tooltip => "_NET_WM_WINDOW_TYPE_TOOLTIP",
        WmWindowType::Utility => "_NET_WM_WINDOW_TYPE_UTILITY",
    }
}

/// `WM_NORMAL_HINTS` (ICCCM 4.1.2.3), as the client wrote them.
fn size_hints(hints: Option<&x11rb::properties::WmSizeHints>) -> Json {
    use x11rb::properties::WmSizeHintsSpecification as Spec;
    let Some(h) = hints else { return Json::Null };
    let pair = |p: Option<(i32, i32)>| p.map(|(w, h)| json!([w, h]));
    json!({
        "min_size": pair(h.min_size),
        "max_size": pair(h.max_size),
        "base_size": pair(h.base_size),
        "size_increment": pair(h.size_increment),
        "aspect": h.aspect.map(|(min, max)| json!([[min.numerator, min.denominator], [max.numerator, max.denominator]])),
        "position": h.position.map(|(spec, x, y)| json!({ "by": if matches!(spec, Spec::UserSpecified) { "user" } else { "program" }, "x": x, "y": y })),
        "size": h.size.map(|(spec, w, hh)| json!({ "by": if matches!(spec, Spec::UserSpecified) { "user" } else { "program" }, "width": w, "height": hh })),
        "win_gravity": h.win_gravity.map(|g| format!("{g:?}")),
    })
}

/// `_MOTIF_WM_HINTS` words (flags, functions, decorations, input mode,
/// status), as the client wrote them.
fn motif(words: &[u32]) -> Json {
    if words.is_empty() {
        return Json::Null;
    }
    let flags = words[0];
    json!({
        "flags": flags,
        "functions": (flags & 1 != 0).then(|| words.get(1).copied()).flatten(),
        "decorations": (flags & 2 != 0).then(|| words.get(2).copied()).flatten(),
        "input_mode": (flags & 4 != 0).then(|| words.get(3).copied()).flatten(),
        "status": (flags & 8 != 0).then(|| words.get(4).copied()).flatten(),
    })
}

/// The X11 side of a window: what its client wrote, as either window
/// manager keeps it.
fn x11_properties(x: &X11Window) -> Json {
    let mut out = json!({
        "window": xid(x.window_id()),
        "override_redirect": x.is_override_redirect(),
        "wm_class": [x.instance(), x.class()],
        "wm_transient_for": x.transient_for().map(xid),
        "net_wm_pid": x.pid(),
        "gtk_frame_extents": x.shadow(),
    });
    let extra = match x {
        X11Window::Smithay(s) => {
            let mut state = Vec::new();
            for (on, name) in [
                (s.is_modal(), "_NET_WM_STATE_MODAL"),
                (s.is_maximized(), "_NET_WM_STATE_MAXIMIZED_HORZ"),
                (s.is_maximized(), "_NET_WM_STATE_MAXIMIZED_VERT"),
                (s.is_fullscreen(), "_NET_WM_STATE_FULLSCREEN"),
                (s.is_hidden(), "_NET_WM_STATE_HIDDEN"),
                (s.is_above(), "_NET_WM_STATE_ABOVE"),
                (s.is_below(), "_NET_WM_STATE_BELOW"),
                (s.is_skip_taskbar(), "_NET_WM_STATE_SKIP_TASKBAR"),
                (s.is_skip_pager(), "_NET_WM_STATE_SKIP_PAGER"),
                (s.is_sticky(), "_NET_WM_STATE_STICKY"),
                (s.is_shaded(), "_NET_WM_STATE_SHADED"),
                (s.demands_attention(), "_NET_WM_STATE_DEMANDS_ATTENTION"),
                (s.is_activated(), "_NET_WM_STATE_FOCUSED"),
            ] {
                if on {
                    state.push(name);
                }
            }
            state.sort_unstable();
            let m = s.motif_hints();
            let mut protocols = Vec::new();
            if matches!(s.input_model(), smithay::xwayland::xwm::WmInputModel::LocallyActive | smithay::xwayland::xwm::WmInputModel::GloballyActive) {
                protocols.push("WM_TAKE_FOCUS");
            }
            if s.sync_request_supported() {
                protocols.push("_NET_WM_SYNC_REQUEST");
            }
            let hints = s.hints();
            json!({
                "window_manager": "smithay",
                "managed": !s.is_override_redirect(),
                "mapped": s.is_mapped(),
                // Smithay's window manager keeps the first type it knows.
                "net_wm_window_type": s.window_type().map(window_type_atom).into_iter().collect::<Vec<_>>(),
                "net_wm_state": state,
                "wm_normal_hints": size_hints(s.size_hints().as_ref()),
                "motif_wm_hints": json!({
                    "functions": m.functions.map(|f| f.bits()),
                    "decorations": m.decorations.map(|d| d.bits()),
                }),
                // Smithay's window manager tells only these apart.
                "wm_protocols": protocols,
                "net_startup_id": s.startup_id(),
                "wm_hints": hints.map(|h| json!({
                    "input": h.input,
                    "urgent": h.urgent,
                    "initial_state": h.initial_state.map(|s| format!("{s:?}")),
                })),
            })
        }
        X11Window::Helix(w) => {
            let i = w.inspect();
            let hints = w.hints();
            json!({
                "window_manager": "helix",
                "managed": i.managed,
                "mapped": i.viewable,
                "net_wm_window_type": i.window_types,
                "net_wm_state": i.net_state,
                "wm_normal_hints": size_hints(i.size_hints.as_ref()),
                "motif_wm_hints": motif(&i.motif),
                "wm_protocols": i.protocols,
                "net_startup_id": i.startup_id,
                "wm_hints": i.hints_set.then(|| json!({
                    "input": hints.input,
                    "urgent": hints.urgent,
                    "initial_state": if hints.iconic { "Iconic" } else { "Normal" },
                })),
                "sync_request": i.sync.map(|(counter, broken)| json!({ "counter": counter, "timed_out": broken })),
            })
        }
    };
    if let (Some(out), Json::Object(extra)) = (out.as_object_mut(), extra) {
        out.extend(extra);
    }
    out
}

/// What the surface tree of `root` holds now.
fn surface_state(root: &WlSurface) -> Json {
    use smithay::backend::renderer::utils::RendererSurfaceStateUserData;
    use smithay::wayland::fractional_scale::with_fractional_scale;
    use smithay::wayland::viewporter::ViewportCachedState;
    let mut out = with_states(root, |states| {
        let (buffer, scale, transform) = match states.data_map.get::<RendererSurfaceStateUserData>() {
            Some(r) => {
                let r = r.lock().unwrap_or_else(|e| e.into_inner());
                (r.buffer_size().map(size), r.buffer_scale(), format!("{:?}", r.buffer_transform()))
            }
            None => {
                let mut attrs = states.cached_state.get::<SurfaceAttributes>();
                let a = attrs.current();
                (None, a.buffer_scale, format!("{:?}", a.buffer_transform))
            }
        };
        let fractional = with_fractional_scale(states, |f| f.preferred_scale());
        let viewport = {
            let mut cached = states.cached_state.get::<ViewportCachedState>();
            let v = cached.current();
            (v.src.is_some() || v.dst.is_some()).then(|| {
                json!({
                    "source": v.src.map(|s| json!({ "x": s.loc.x, "y": s.loc.y, "width": s.size.w, "height": s.size.h })),
                    "destination": v.dst.map(size),
                })
            })
        };
        json!({
            "id": root.id().protocol_id(),
            "buffer_size": buffer,
            "buffer_scale": scale,
            "buffer_transform": transform,
            "preferred_fractional_scale": fractional,
            "viewport": viewport,
        })
    });
    let mut subsurfaces = 0;
    with_surface_tree_downward(
        root,
        (),
        |_, _, _| TraversalAction::DoChildren(()),
        |s, states, _| {
            if s != root && states.role == Some("subsurface") {
                subsurfaces += 1;
            }
        },
        |_, _, _| true,
    );
    let (commits, last) = super::activation_report::commits(root);
    if let Some(o) = out.as_object_mut() {
        o.insert("subsurfaces".into(), json!(subsurfaces));
        o.insert("popups".into(), json!(PopupManager::popups_for_surface(root).count()));
        o.insert("commits".into(), json!(commits));
        o.insert("last_commit_ms_ago".into(), json!(last.map(ms_since)));
        o.insert("frame_callbacks_pending".into(), json!(super::activation_report::callbacks_waiting(root)));
    }
    out
}

impl Helix {
    /// Answer a question from `org.helixdesktop.Windows`.
    pub fn inspect_query(&mut self, query: Query) {
        let answer = match query.what {
            What::Windows => {
                let ids = self.windows_with_ids();
                Json::Array(ids.iter().map(|(id, w)| self.describe_window(*id, w, &ids)).collect())
            }
            What::Window(id) => {
                let ids = self.windows_with_ids();
                ids.iter().find(|(i, _)| *i == id).map_or(Json::Null, |(id, w)| self.describe_window(*id, w, &ids))
            }
            What::Active => {
                let ids = self.windows_with_ids();
                let focused = self.focused_window();
                ids.iter().find(|(_, w)| Some(w) == focused.as_ref()).map_or(Json::Null, |(id, w)| self.describe_window(*id, w, &ids))
            }
            What::At(x, y) => {
                let window = self.window_under((f64::from(x) + 0.5, f64::from(y) + 0.5).into()).map(|(w, _)| w.clone());
                // A click on a title bar Helix draws picks its window.
                let window = window.or_else(|| self.frame_under((f64::from(x) + 0.5, f64::from(y) + 0.5).into()).map(|(w, _)| w));
                let ids = self.windows_with_ids();
                window.and_then(|w| ids.iter().find(|(_, known)| *known == w).map(|(id, _)| json!(id))).unwrap_or(Json::Null)
            }
            What::Outputs => self.inspect_outputs(),
            What::Watched => {
                self.tell_window_watchers();
                Json::Null
            }
            What::Workspaces => {
                let layout = self.workspaces.layout;
                json!({ "count": layout.count, "active": layout.active })
            }
            What::Compositor => json!({
                "version": env!("CARGO_PKG_VERSION"),
                "x11_window_manager": if self.hxwm.is_some() { json!("helix") } else if self.xwm.is_some() { json!("smithay") } else { Json::Null },
                "x11_window_manager_selected": if super::xwm::helix_selected() { "helix" } else { "smithay" },
                "xwayland_display": self.xdisplay.map(|d| format!(":{d}")),
                "xwayland_scale": self.xwayland_scale,
                "backend": if self.udev.is_some() { "drm" } else if self.headless { "headless" } else { "nested" },
            }),
        };
        let _ = query.reply.send(answer);
    }

    fn inspect_outputs(&self) -> Json {
        let primary = self.primary();
        Json::Array(
            self.space
                .outputs()
                .map(|o| {
                    let mode = o.current_mode();
                    json!({
                        "name": o.name(),
                        "description": o.description(),
                        "geometry": self.space.output_geometry(o).map(rect),
                        "scale": o.current_scale().fractional_scale(),
                        "transform": format!("{:?}", o.current_transform()),
                        "mode": mode.map(|m| json!({ "width": m.size.w, "height": m.size.h, "refresh_mhz": m.refresh })),
                        "primary": primary.as_ref() == Some(o),
                    })
                })
                .collect(),
        )
    }

    /// Every 50 ms: tell `org.helixdesktop.Windows` watchers which of
    /// their windows changed, appeared or went away since last time.
    pub fn tell_window_watchers(&mut self) {
        let (every, watched) = {
            let watchers = helix_comp::windows::lock(&self.window_watchers);
            if watchers.is_empty() {
                if self.inspect.seen.is_some() {
                    self.inspect.fingerprints.clear();
                    self.inspect.seen = None;
                }
                return;
            }
            (watchers.every(), watchers.ids())
        };
        let ids = self.windows_with_ids();
        let before = self.inspect.seen.take();
        let mut changed = Vec::new();
        for (id, window) in &ids {
            if !every && !watched.contains(id) {
                continue;
            }
            let print = fingerprint(&self.describe_window(*id, window, &ids));
            match self.inspect.fingerprints.insert(*id, print) {
                Some(old) if old != print => changed.push(*id),
                // A window that was not there before.
                None if before.as_ref().is_some_and(|seen| !seen.contains(id)) => changed.push(*id),
                _ => {}
            }
        }
        let now: HashSet<u32> = ids.iter().map(|(id, _)| *id).collect();
        let fingerprints = &mut self.inspect.fingerprints;
        changed.extend(fingerprints.keys().filter(|id| !now.contains(id)).copied());
        fingerprints.retain(|id, _| now.contains(id) && (every || watched.contains(id)));
        self.inspect.seen = Some(now);
        if changed.is_empty() {
            return;
        }
        let watchers = helix_comp::windows::lock(&self.window_watchers);
        for id in changed {
            let to = watchers.to(id);
            if !to.is_empty() {
                let _ = self.events.send(helix_comp::Event::WindowChanged { id, to });
            }
        }
    }

    /// An activation of `window` was decided (`how`: what asked for it).
    pub(super) fn note_activation(&mut self, window: &Window, how: &'static str, result: String) {
        let kept = &mut self.inspect.activations;
        kept.retain(|(w, at, _, _)| w.alive() && at.elapsed() < Duration::from_secs(3600));
        if kept.iter().filter(|(w, _, _, _)| w == window).count() >= ACTIVATIONS_KEPT {
            if let Some(i) = kept.iter().position(|(w, _, _, _)| w == window) {
                kept.remove(i);
            }
        }
        kept.push((window.clone(), Instant::now(), how, result));
    }

    /// Log `window`'s object when it is mapped (`helix_comp::windows`
    /// at debug).
    pub(super) fn log_mapped(&mut self, window: &Window) {
        if !tracing::enabled!(target: LOG_TARGET, tracing::Level::DEBUG) {
            return;
        }
        let ids = self.windows_with_ids();
        let Some((id, _)) = ids.iter().find(|(_, w)| w == window) else { return };
        let described = self.describe_window(*id, window, &ids);
        tracing::debug!(target: LOG_TARGET, id, window = %described, "window mapped");
    }

    /// One window's object.
    fn describe_window(&mut self, id: u32, window: &Window, ids: &[(u32, Window)]) -> Json {
        let id_of = |w: &Window| ids.iter().find(|(_, known)| known == w).map(|(id, _)| *id);
        let (app_id, title) = super::window_list::describe(window);
        let surface = super::wm::surface_of(window);
        let wayland_client = surface.as_ref().and_then(|s| s.client());
        let (pid, sandboxed, sandboxed_app_id) = match window.x11_surface() {
            // _NET_WM_PID is the app's word: unknown when no such process.
            Some(x) => {
                let process = x.pid().filter(|pid| std::path::Path::new(&format!("/proc/{pid}")).exists());
                let sandboxed = process.map(helix_comp::client_socket::sandboxed);
                let app_id = process.filter(|_| sandboxed == Some(true)).and_then(helix_comp::client_socket::sandboxed_app_id);
                (x.pid(), sandboxed, app_id)
            }
            None => {
                let state = wayland_client.as_ref().and_then(|c| c.get_data::<ClientState>());
                (
                    wayland_client.as_ref().and_then(|c| c.get_credentials(&self.display_handle).ok()).map(|c| c.pid.max(0) as u32),
                    wayland_client.as_ref().map(|_| state.is_some_and(|s| s.sandboxed)),
                    state.and_then(|s| s.sandboxed_app_id.clone()),
                )
            }
        };
        let focused = self.focused_window().as_ref() == Some(window);
        let shown = self.space.elements().any(|w| w == window);
        let stacking = self.space.elements().rev().position(|w| w == window);
        let minimized = self.minimized_at(window).is_some();
        let parked = self.workspaces.is_parked(window);
        let location = self.space.element_location(window).or_else(|| self.minimized_at(window)).or_else(|| self.workspaces.parked_at(window));
        let geometry = location.map(|at| Rectangle::new(at, window.geometry().size));
        let output = self.output_of(window);
        let scale = output.as_ref().map_or(1.0, |o| o.current_scale().fractional_scale());
        let physical = geometry.map(|g| {
            let p = g.to_f64().to_physical(scale).to_i32_round::<i32>();
            json!({ "x": p.loc.x, "y": p.loc.y, "width": p.size.w, "height": p.size.h })
        });
        let taken_over = [(Takeover::Maximized, "maximized"), (Takeover::Fullscreen, "fullscreen"), (Takeover::TiledLeft, "tiled_left"), (Takeover::TiledRight, "tiled_right")]
            .into_iter()
            .find(|(kind, _)| self.is_taken_over(window, *kind))
            .map(|(_, name)| name);
        let workspace = if self.workspaces.is_sticky(window) { json!("all") } else { json!(self.workspace_of(window)) };
        let unlisted = super::window_list::unlisted_because(window);
        let parent = self.parent_of(window).and_then(|p| id_of(&p));
        let frame = self.describe_frame(window);
        let actions = self.describe_actions(window, unlisted, taken_over);
        let inhibitors = surface.as_ref().map(|s| self.inhibitors_of(s)).unwrap_or(Json::Null);
        let activations: Vec<Json> = self
            .inspect
            .activations
            .iter()
            .filter(|(w, _, _, _)| w == window)
            .map(|(_, at, how, result)| json!({ "ms_ago": ms_since(*at), "by": how, "result": result }))
            .collect();
        let mut out = json!({
            "id": id,
            "title": title,
            "app_id": app_id,
            "pid": pid,
            "sandboxed": sandboxed,
            "sandboxed_app_id": sandboxed_app_id,
            "kind": if window.x11_surface().is_some() { "x11" } else { "wayland" },
            "listed": unlisted.is_none(),
            "unlisted_because": unlisted,
            "parent": parent,
            "modal": self.is_modal(window),
            "geometry": geometry.map(rect),
            "physical_geometry": physical,
            "output": output.as_ref().map(|o| o.name()),
            "scale": scale,
            "workspace": workspace,
            "stacking": stacking,
            "shown": shown,
            "focused": focused,
            "minimized": minimized,
            "on_other_workspace": parked,
            "taken_over": taken_over,
            "always_on_top": self.above.contains(window),
            "wants_attention": self.attention.contains(window),
            "frame": frame,
            "actions": actions,
            "inhibitors": inhibitors,
            "activations": activations,
            "icon": self.describe_icon(window),
            "surface": surface.as_ref().map(surface_state),
        });
        let o = out.as_object_mut().expect("an object");
        if let Some(toplevel) = window.toplevel() {
            o.insert("wayland".into(), self.describe_toplevel(toplevel.wl_surface(), &id_of));
        }
        if let Some(x) = window.x11_surface() {
            let mut props = x11_properties(x);
            if let Some(p) = props.as_object_mut() {
                p.insert("requested_geometry".into(), rect(x.last_configure()));
            }
            o.insert("x11".into(), props);
        }
        out
    }

    /// The `xdg_toplevel` side of a window.
    fn describe_toplevel(&self, surface: &WlSurface, id_of: &dyn Fn(&Window) -> Option<u32>) -> Json {
        let (parent, dialog, sent, acked, unacked, initial) = with_states(surface, |states| {
            let Some(data) = states.data_map.get::<XdgToplevelSurfaceData>() else { return Default::default() };
            let data = data.lock().unwrap_or_else(|e| e.into_inner());
            let dialog = format!("{:?}", data.dialog_hint).to_lowercase();
            let sent = data.pending_configures().last().map(|c| (u32::from(c.serial), c.state.clone())).or_else(|| data.last_acked.as_ref().map(|c| (u32::from(c.serial), c.state.clone())));
            let acked = data.last_acked.as_ref().map(|c| (u32::from(c.serial), c.state.clone()));
            (data.parent.clone(), dialog, sent, acked, data.pending_configures().len(), data.initial_configure_sent)
        });
        let (min, max, window_geometry) = with_states(surface, |states| {
            let mut cached = states.cached_state.get::<SurfaceCachedState>();
            let c = cached.current();
            (c.min_size, c.max_size, c.geometry)
        });
        let current = with_states(surface, |states| {
            let mut cached = states.cached_state.get::<smithay::wayland::shell::xdg::ToplevelCachedState>();
            cached.current().last_acked.as_ref().map(|c| c.state.clone())
        });
        let capabilities: Vec<String> = current
            .as_ref()
            .or(sent.as_ref().map(|(_, s)| s))
            .map(|s| s.capabilities.capabilities().map(|c| format!("{c:?}").to_lowercase()).collect())
            .unwrap_or_default();
        let parent = parent.and_then(|p| self.window_for_surface(&p)).and_then(|w| id_of(&w));
        json!({
            // Helix offers no xdg-decoration (as mutter): Wayland apps draw
            // their own frames.
            "decoration": { "protocol": null, "requested": null, "mode": "client_side" },
            "parent": parent,
            "dialog": dialog,
            "min_size": hint(min),
            "max_size": hint(max),
            "window_geometry": window_geometry.map(rect),
            "initial_configure_sent": initial,
            "last_configure": sent.map(|(serial, s)| { let mut j = toplevel_state(&s); j["serial"] = json!(serial); j }),
            "last_acked": acked.map(|(serial, s)| { let mut j = toplevel_state(&s); j["serial"] = json!(serial); j }),
            "configures_unacked": unacked,
            "states": current.as_ref().map(|s| states_of(&s.states)).unwrap_or_default(),
            "capabilities": capabilities,
            // xdg-toplevel-tag is not offered.
            "tag": null,
        })
    }

    /// Who draws `window`'s frame, and why.
    fn describe_frame(&self, window: &Window) -> Json {
        if super::frames::framed(window) {
            return json!({ "drawn_by": "helix", "title_bar_height": super::frames::frame_top(window), "why": "an X11 app window that does not ask for no decorations" });
        }
        let Some(x) = window.x11_surface() else {
            return json!({ "drawn_by": "client", "title_bar_height": 0, "why": "Wayland apps draw their own frames (Helix offers no xdg-decoration, as mutter)" });
        };
        let (by, why) = if x.is_override_redirect() {
            ("none", "override-redirect".to_owned())
        } else if x.is_fullscreen() {
            ("none", "full screen".to_owned())
        } else if super::xwayland::x11_kind(x) != super::xwayland::X11Kind::App {
            ("none", format!("window type {}", x.window_type().map_or("unknown", window_type_atom)))
        } else if x.is_decorated() {
            ("client", "_MOTIF_WM_HINTS asks for no decorations".to_owned())
        } else {
            ("none", "unknown".to_owned())
        };
        json!({ "drawn_by": by, "title_bar_height": 0, "why": why })
    }

    /// Which moves are allowed, how, and if not, why.
    fn describe_actions(&self, window: &Window, unlisted: Option<&'static str>, taken_over: Option<&'static str>) -> Json {
        let modifier = self.wm_settings.modifier.map(|m| {
            let mut name = String::new();
            for (on, part) in [(m.logo, "<Super>"), (m.alt, "<Alt>"), (m.ctrl, "<Control>"), (m.shift, "<Shift>")] {
                if on {
                    name.push_str(part);
                }
            }
            name
        });
        let x11 = window.x11_surface();
        let framed = super::frames::framed(window);
        let action = |allowed: bool, ways: Vec<String>, why: Option<String>| json!({ "allowed": allowed, "ways": ways, "why_not": why });
        if super::wm::is_override_redirect(window) {
            let no = || action(false, Vec::new(), Some("override-redirect: the app places it and Helix does not manage it".into()));
            return json!({ "move": no(), "resize": no(), "window_menu": no() });
        }
        let mut move_ways = Vec::new();
        let mut resize_ways = Vec::new();
        if framed {
            move_ways.push("dragging Helix's title bar".to_owned());
            resize_ways.push("dragging the frame's edges".to_owned());
        }
        match x11 {
            None => {
                move_ways.push("the app's own frame (xdg_toplevel.move)".into());
                resize_ways.push("the app's own frame (xdg_toplevel.resize)".into());
            }
            Some(_) => {
                move_ways.push("the app (_NET_WM_MOVERESIZE)".into());
                resize_ways.push("the app (_NET_WM_MOVERESIZE)".into());
            }
        }
        if let Some(m) = &modifier {
            move_ways.push(format!("{m} + left drag (mouse-button-modifier)"));
            let button = if self.wm_settings.resize_with_right_button { "right" } else { "middle" };
            resize_ways.push(format!("{m} + {button} drag"));
        }
        move_ways.push("the window menu's Move (keyboard)".into());
        let resize_no = if super::wm_behavior::fixed_size(window) {
            Some("fixed size (its minimum and maximum sizes are equal)".to_owned())
        } else {
            match taken_over {
                Some("maximized") => Some("maximized (restore it first)".to_owned()),
                Some("fullscreen") => Some("full screen".to_owned()),
                _ => None,
            }
        };
        let menu_listener = self.window_list.listeners.iter().any(|l| l.version() >= 4);
        let menu_no = match (unlisted, menu_listener) {
            (Some(why), _) => Some(format!("the shell does not list it ({why})")),
            (None, false) => Some("no shell to show it".to_owned()),
            (None, true) => None,
        };
        let mut menu_ways = vec!["Alt+Space (activate-window-menu)".to_owned()];
        if framed {
            menu_ways.push("a right click on Helix's title bar".into());
        }
        if x11.is_none() {
            menu_ways.push("the app (xdg_toplevel.show_window_menu)".into());
        }
        if let Some(m) = &modifier {
            let button = if self.wm_settings.resize_with_right_button { "middle" } else { "right" };
            menu_ways.push(format!("{m} + {button} click"));
        }
        json!({
            "move": action(true, move_ways, None),
            "resize": action(resize_no.is_none(), if resize_no.is_none() { resize_ways } else { Vec::new() }, resize_no),
            "window_menu": action(menu_no.is_none(), if menu_no.is_none() { menu_ways } else { Vec::new() }, menu_no),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watchers_are_not_told_of_what_changes_all_the_time() {
        let window = json!({ "id": 3, "title": "a", "geometry": { "x": 0, "y": 0, "width": 10, "height": 10 },
            "surface": { "commits": 5, "last_commit_ms_ago": 10, "frame_callbacks_pending": 1 }, "activations": [{ "ms_ago": 3, "by": "click" }] });
        let mut busy = window.clone();
        busy["surface"]["commits"] = json!(6);
        busy["surface"]["last_commit_ms_ago"] = json!(0);
        busy["surface"]["frame_callbacks_pending"] = json!(0);
        busy["activations"][0]["ms_ago"] = json!(900);
        assert_eq!(fingerprint(&window), fingerprint(&busy));
        for (key, value) in [("title", json!("b")), ("geometry", json!({ "x": 1, "y": 0, "width": 10, "height": 10 })), ("activations", json!([{ "ms_ago": 3, "by": "keyboard" }]))] {
            let mut changed = window.clone();
            changed[key] = value;
            assert_ne!(fingerprint(&window), fingerprint(&changed), "{key}");
        }
        // Moved between arrays: still a change.
        assert_ne!(fingerprint(&json!({ "a": [1], "b": [] })), fingerprint(&json!({ "a": [], "b": [1] })));
    }
}
