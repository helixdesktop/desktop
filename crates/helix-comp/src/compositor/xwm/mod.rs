//! Helix's own X11 window manager for Xwayland (helixdesktop/desktop#191),
//! the default; `HELIX_XWM=smithay` runs Smithay's instead (until it is
//! removed).
//!
//! Written from ICCCM, EWMH and Xwayland's `xwayland_shell_v1` serial
//! association. It does not reparent: client windows stay children of the
//! root, are moved and stacked there, and the title bar Helix draws is
//! announced in `_NET_FRAME_EXTENTS`. This part covers becoming the window
//! manager, pairing X11 windows with their Wayland surfaces, mapping and
//! withdrawing, override-redirect windows, configure requests, the
//! window properties Helix reads, EWMH states and activation requests,
//! the client lists, closing, the clipboard and primary selection
//! (`selection`), and drag and drop between X11 and Wayland apps
//! (`dnd`).
//!
//! It never waits for an X reply on the compositor's thread (#223): a
//! client holding the X server (XGrabServer) or a busy Xwayland would
//! stop the whole desktop. Requests are sent from here; their replies are
//! waited for on a thread of their own ([`Reply`]), and what was to be
//! done with them runs when they come ([`Xwm::after`]). Until then, later
//! X events wait in order behind them, so each is handled as it would be
//! with the reply in hand.

mod atoms;
mod dnd;
mod focus;
mod pairing;
mod props;
mod selection;
pub mod window;

use std::collections::{HashMap, VecDeque};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::AtomicU32;
use std::sync::Arc;

use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::reexports::wayland_server::{Client, Resource};
use smithay::utils::{Logical, Rectangle};
use x11rb::connection::{Connection, ReplyOrError, RequestConnection, SequenceNumber};
use x11rb::errors::{ConnectionError, ReplyOrIdError};
use x11rb::protocol::xproto::{
    AtomEnum, ChangeWindowAttributesAux, ConfigureRequestEvent, ConfigureWindowAux, ConnectionExt as _,
    CreateWindowAux, EventMask, PropMode, StackMode, Window as XId, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::{DefaultStream, RustConnection};
use x11rb::wrapper::ConnectionExt as _;

pub use atoms::Atoms;
pub use dnd::{DragCmd, XOffer, XSource};
pub use window::XWin;

/// Which X11 window manager runs: Helix's (the default) or Smithay's.
/// Replies to requests the window manager sent, waited for on their own
/// thread: `replies[i]` for the `i`-th request of a [`Xwm::after`] (`None`
/// for an error, or when Xwayland went away).
#[derive(Debug)]
pub struct Reply {
    token: u64,
    replies: Vec<Option<Vec<u8>>>,
}

/// What to do once a request's replies are in.
pub(super) type Cont = Box<dyn FnOnce(&mut Xwm, Vec<Option<Vec<u8>>>, &mut Vec<Action>) -> Result<(), ReplyOrIdError>>;

/// A request's sequence numbers and what to do with their replies, from a
/// part of the window manager without the whole of it at hand
/// (`selection`, `dnd`): [`Xwm::absorb`] takes them.
pub(super) type Later = (Vec<SequenceNumber>, Cont);

/// A request's sequence number, its reply kept for the reply thread
/// (dropping the cookie would throw the reply away).
pub(super) fn keep<C: RequestConnection + ?Sized, R: x11rb::x11_utils::TryParse>(cookie: x11rb::cookie::Cookie<'_, C, R>) -> SequenceNumber {
    let seq = cookie.sequence_number();
    std::mem::forget(cookie);
    seq
}

/// A reply's fields, if it came.
pub(super) fn parse<R: x11rb::x11_utils::TryParse>(reply: Option<Vec<u8>>) -> Option<R> {
    reply.and_then(|b| R::try_parse(&b).ok().map(|(r, _)| r))
}

/// Whether `HELIX_XWM` asks for Helix's window manager: unless it says
/// `smithay`, it does (the default since #191).
pub fn helix_asked() -> bool {
    std::env::var("HELIX_XWM").map_or(true, |v| v != "smithay")
}

/// Whether Helix's window manager runs Xwayland's windows: the one
/// `HELIX_XWM` asks for ([`helix_asked`]), unless it failed to start this
/// session and the other took over ([`fall_back`], #270).
pub fn helix_selected() -> bool {
    helix_asked() != FELL_BACK.load(std::sync::atomic::Ordering::Relaxed)
}

/// Set once the window manager `HELIX_XWM` asks for has failed to start:
/// the other runs Xwayland's windows for the rest of the session.
static FELL_BACK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The chosen window manager failed to start: use the other from now on.
/// False if that already happened (the other failed too: no more tries).
pub fn fall_back() -> bool {
    !FELL_BACK.swap(true, std::sync::atomic::Ordering::Relaxed)
}

/// The name of the window manager in use, for the log.
pub fn selected_name() -> &'static str {
    if helix_selected() { "Helix's X11 window manager" } else { "Smithay's X11 window manager" }
}

/// Fault injection for tests (#270): with `HELIX_XWM_FAIL_START=1`, the
/// window manager `HELIX_XWM` asks for (Helix's unless it says
/// `smithay`) fails to start (Helix's partway
/// through becoming the window manager, Smithay's before it begins), as
/// one would on an X server it cannot handle. Debug builds only: release
/// builds ignore it.
pub fn start_fails_for_test() -> bool {
    cfg!(debug_assertions) && !FELL_BACK.load(std::sync::atomic::Ordering::Relaxed) && std::env::var("HELIX_XWM_FAIL_START").is_ok_and(|v| v == "1")
}

/// What the window manager asks of the compositor.
#[derive(Debug)]
pub enum Action {
    /// A client asks for its window to be shown (MapRequest).
    MapRequest(XWin),
    /// An override-redirect window (a menu, a tooltip) was shown.
    MappedOverride(XWin),
    /// Withdrawn, or an override-redirect window hidden.
    Unmapped(XWin),
    Destroyed(XWin),
    /// The window asks to move or resize (logical coordinates).
    ConfigureRequest { window: XWin, x: Option<i32>, y: Option<i32>, w: Option<i32>, h: Option<i32> },
    /// An override-redirect window moved or resized itself.
    OverrideConfigured(XWin, Rectangle<i32, Logical>),
    HintsChanged(XWin),
    /// The window got its Wayland surface.
    Associated(XWin),
    /// The app moved the X focus to another of its own windows (Steam,
    /// Zoom): Helix's keyboard focus follows, without raising it (#234).
    AppFocused(XWin),
    /// `_NET_WM_STATE` requests: (state, on).
    Fullscreen(XWin, bool),
    /// `_NET_WM_FULLSCREEN_MONITORS` changed (or was dropped, naming a
    /// monitor there isn't): a full-screen window covers them now.
    FullscreenMonitors(XWin),
    Maximize(XWin, bool),
    Above(XWin, bool),
    Modal(XWin, bool),
    /// `_NET_ACTIVE_WINDOW`: who asks (EWMH source), and the window the
    /// client says is active now.
    Activate { window: XWin, source: u32, current: Option<XWin> },
    /// `WM_CHANGE_STATE` to Iconic.
    Minimize(XWin),
    /// `_NET_WM_MOVERESIZE`: a move, or a resize by xdg edge bits.
    Move(XWin),
    Resize(XWin, u32),
    /// `_NET_CLOSE_WINDOW`.
    Close(XWin),
    /// `_NET_WM_MOVERESIZE` with the keyboard (EWMH 9, 10): moved or
    /// resized with the keys, as Move and Resize in the window menu.
    KeyboardMove(XWin),
    KeyboardResize(XWin),
    /// `_NET_WM_MOVERESIZE` cancel (EWMH 11): a move or resize of this
    /// window going on ends.
    CancelMoveResize(XWin),
    /// `_NET_REQUEST_FRAME_EXTENTS`: the window (not shown yet) wants
    /// `_NET_FRAME_EXTENTS` set as it would be ([`XWin::set_frame_extents`]).
    RequestFrameExtents(XWin),
    /// Its `_MOTIF_WM_HINTS` or window type changed after it was shown:
    /// whether Helix draws its title bar may have changed.
    DecorationsChanged(XWin),
    /// `_NET_CURRENT_DESKTOP`: a pager asks for this workspace.
    SwitchDesktop(u32),
    /// `_NET_WM_DESKTOP`: the window asks to go to this workspace
    /// (`u32::MAX`: all of them).
    MoveToDesktop(XWin, u32),
    /// An X11 app owns the selection now, with these (Wayland) types.
    SelectionOffered(smithay::wayland::selection::SelectionTarget, Vec<String>),
    /// The X11 app owning the selection let it go (or went away).
    SelectionCleared(smithay::wayland::selection::SelectionTarget),
    /// An X11 app pastes the Wayland selection as `mime`: it is to be
    /// written to `fd`.
    SelectionWanted { selection: smithay::wayland::selection::SelectionTarget, mime: String, fd: OwnedFd },
    /// Watch a transfer's pipe (for writing, or reading) and call
    /// [`Xwm::selection_ready`] when it is ready, until that says stop.
    Watch { id: u64, fd: OwnedFd, write: bool },
    /// Stop watching a transfer's pipe.
    Unwatch(u64),
    /// An X11 app took XdndSelection: a drag, if a button is held.
    XDragOffered,
    /// The X11 app's drag is gone (it or its window went away).
    XDragGone,
}

pub struct Xwm {
    conn: Arc<RustConnection>,
    atoms: Atoms,
    root: XId,
    check: XId,
    client: Client,
    active: Arc<AtomicU32>,
    /// See `Shared::given`.
    given: Arc<AtomicU32>,
    /// See `Shared::focus_seq`.
    focus_seq: Arc<AtomicU32>,
    /// The bits of a resource id that are the client's own: windows of
    /// one X client share the rest (the server's resource-id base). The
    /// X protocol has no "which client owns this window"; comparing the
    /// ids without these bits tells windows of one client apart from
    /// others' (`focus_in`: an app moving the focus among its own
    /// windows), as mutter and wlroots do.
    id_mask: u32,
    /// Every window the X server told us about, by id.
    windows: HashMap<XId, XWin>,
    /// Windows paired with their surfaces, by serial.
    pairing: pairing::Pairing<XId, WlSurface>,
    /// Managed windows, in the order they were mapped, and bottom to top:
    /// what `_NET_CLIENT_LIST` and `_NET_CLIENT_LIST_STACKING` publish.
    /// Only the X stacking of managed windows is tracked here; Helix's
    /// own stacking (the space) decides what is shown, and `raise` keeps
    /// the X stack in the same order for apps and drags that read it.
    client_list: Vec<XId>,
    stacking: Vec<XId>,
    selections: selection::Selections,
    dnd: dnd::Dnd,
    /// 32-bit ARGB picture format, for cursors (asked once, at start).
    argb_format: Option<u32>,
    /// Requests whose replies the reply thread waits for.
    waiter: std::sync::mpsc::Sender<(u64, Vec<SequenceNumber>)>,
    pending: HashMap<u64, Cont>,
    next_token: u64,
    /// X events handled after the pending replies, in order.
    queued: VecDeque<Event>,
    /// What the root's work area and desktop properties say now (written
    /// again only when they change).
    published: (Vec<u32>, Vec<u32>, [u32; 4]),
}

impl std::fmt::Debug for Xwm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Xwm").field("root", &self.root).field("windows", &self.windows.len()).finish()
    }
}

/// Why the window manager could not start.
#[derive(Debug)]
pub struct StartError(String);

impl std::fmt::Display for StartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl<E: std::error::Error> From<E> for StartError {
    fn from(err: E) -> Self {
        Self(err.to_string())
    }
}

impl Xwm {
    /// Become the window manager on the connection Xwayland gave its
    /// window manager. Returns it and a file descriptor that is readable
    /// when X events are waiting.
    pub fn start(socket: UnixStream, client: Client) -> Result<(Self, OwnedFd, smithay::reexports::calloop::channel::Channel<Reply>), StartError> {
        let (stream, _) = DefaultStream::from_unix_stream(socket)?;
        let conn = Arc::new(RustConnection::connect_to_stream(stream, 0)?);
        let atoms = Atoms::new(&*conn)?.reply()?;
        let screen = conn.setup().roots[0].clone();
        let root = screen.root;
        conn.change_window_attributes(
            root,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE | EventMask::FOCUS_CHANGE),
        )?
        .check()?;
        if start_fails_for_test() {
            return Err(StartError("HELIX_XWM_FAIL_START=1 (fault injected for a test)".into()));
        }

        // Who the window manager is (EWMH "_NET_SUPPORTING_WM_CHECK"): Java
        // tells window managers apart by it.
        let check = conn.generate_id()?;
        conn.create_window(0, check, root, -1, -1, 1, 1, 0, WindowClass::INPUT_ONLY, x11rb::COPY_FROM_PARENT, &CreateWindowAux::new().override_redirect(1))?;
        conn.change_property32(PropMode::REPLACE, check, atoms._NET_SUPPORTING_WM_CHECK, AtomEnum::WINDOW, &[check])?;
        conn.change_property32(PropMode::REPLACE, root, atoms._NET_SUPPORTING_WM_CHECK, AtomEnum::WINDOW, &[check])?;
        conn.change_property8(PropMode::REPLACE, check, atoms._NET_WM_NAME, atoms.UTF8_STRING, b"Helix")?;
        // The window manager and compositing manager selections (apps use
        // ARGB visuals only with a compositing manager).
        conn.set_selection_owner(check, atoms.WM_S0, x11rb::CURRENT_TIME)?;
        conn.set_selection_owner(check, atoms._NET_WM_CM_S0, x11rb::CURRENT_TIME)?;
        // Xwayland shows a window in a Wayland surface only while it is
        // redirected; the window manager redirects them all (manually: the
        // compositor draws them, from those surfaces).
        {
            use x11rb::protocol::composite::{ConnectionExt as _, Redirect};
            conn.composite_query_version(0, 4)?.reply()?;
            conn.composite_redirect_subwindows(root, Redirect::MANUAL)?;
        }
        // For apps that sync their redraws with resizes
        // (`_NET_WM_SYNC_REQUEST`).
        x11rb::protocol::sync::ConnectionExt::sync_initialize(&*conn, 3, 1)?.reply()?;
        let supported = [
            atoms._NET_SUPPORTED,
            atoms._NET_SUPPORTING_WM_CHECK,
            atoms._NET_WM_NAME,
            atoms._NET_CLIENT_LIST,
            atoms._NET_CLIENT_LIST_STACKING,
            atoms._NET_ACTIVE_WINDOW,
            atoms._NET_CLOSE_WINDOW,
            atoms._NET_FRAME_EXTENTS,
            atoms._NET_WM_MOVERESIZE,
            atoms._NET_WM_STATE,
            atoms._NET_WM_STATE_MODAL,
            atoms._NET_WM_STATE_MAXIMIZED_VERT,
            atoms._NET_WM_STATE_MAXIMIZED_HORZ,
            atoms._NET_WM_STATE_SKIP_TASKBAR,
            atoms._NET_WM_STATE_SKIP_PAGER,
            atoms._NET_WM_STATE_FULLSCREEN,
            atoms._NET_WM_FULLSCREEN_MONITORS,
            atoms._NET_WM_STATE_ABOVE,
            atoms._NET_WM_STATE_FOCUSED,
            atoms._NET_WM_STATE_HIDDEN,
            atoms._NET_WM_WINDOW_TYPE,
            atoms._NET_WM_PID,
            atoms._NET_WM_PING,
            atoms._NET_WM_SYNC_REQUEST,
            atoms._NET_WM_SYNC_REQUEST_COUNTER,
            atoms._NET_WM_STATE_DEMANDS_ATTENTION,
            atoms._NET_WORKAREA,
            atoms._NET_DESKTOP_GEOMETRY,
            atoms._NET_DESKTOP_VIEWPORT,
            atoms._NET_NUMBER_OF_DESKTOPS,
            atoms._NET_CURRENT_DESKTOP,
            atoms._NET_WM_DESKTOP,
            atoms._NET_REQUEST_FRAME_EXTENTS,
            atoms._NET_WM_ALLOWED_ACTIONS,
            atoms._NET_WM_ACTION_MOVE,
            atoms._NET_WM_ACTION_RESIZE,
            atoms._NET_WM_ACTION_MINIMIZE,
            atoms._NET_WM_ACTION_MAXIMIZE_HORZ,
            atoms._NET_WM_ACTION_MAXIMIZE_VERT,
            atoms._NET_WM_ACTION_FULLSCREEN,
            atoms._NET_WM_ACTION_CLOSE,
            atoms._NET_WM_ACTION_ABOVE,
            atoms._NET_WM_ACTION_CHANGE_DESKTOP,
        ];
        conn.change_property32(PropMode::REPLACE, root, atoms._NET_SUPPORTED, AtomEnum::ATOM, &supported)?;
        conn.change_property32(PropMode::REPLACE, root, atoms._NET_CLIENT_LIST, AtomEnum::WINDOW, &[])?;
        conn.change_property32(PropMode::REPLACE, root, atoms._NET_CLIENT_LIST_STACKING, AtomEnum::WINDOW, &[])?;
        conn.change_property32(PropMode::REPLACE, root, atoms._NET_ACTIVE_WINDOW, AtomEnum::WINDOW, &[x11rb::NONE])?;
        // One workspace covering the screen until the compositor says
        // otherwise ([`Xwm::set_work_area`], [`Xwm::set_desktops`]).
        let (sw, sh) = (u32::from(screen.width_in_pixels), u32::from(screen.height_in_pixels));
        conn.change_property32(PropMode::REPLACE, root, atoms._NET_NUMBER_OF_DESKTOPS, AtomEnum::CARDINAL, &[1])?;
        conn.change_property32(PropMode::REPLACE, root, atoms._NET_CURRENT_DESKTOP, AtomEnum::CARDINAL, &[0])?;
        conn.change_property32(PropMode::REPLACE, root, atoms._NET_DESKTOP_GEOMETRY, AtomEnum::CARDINAL, &[sw, sh])?;
        conn.change_property32(PropMode::REPLACE, root, atoms._NET_DESKTOP_VIEWPORT, AtomEnum::CARDINAL, &[0, 0])?;
        conn.change_property32(PropMode::REPLACE, root, atoms._NET_WORKAREA, AtomEnum::CARDINAL, &[0, 0, sw, sh])?;

        let argb_format = {
            use x11rb::protocol::render::{ConnectionExt as _, PictType};
            conn.render_query_pict_formats()?
                .reply()?
                .formats
                .iter()
                .find(|f| f.type_ == PictType::DIRECT && f.depth == 32 && f.direct.alpha_mask == 0xff && f.direct.alpha_shift == 24 && f.direct.red_shift == 16)
                .map(|f| f.id)
        };
        let mut selections = selection::Selections::new(&conn, atoms, root)?;
        let dnd = dnd::Dnd::new(&conn, atoms, root, &mut selections)?;
        let id_mask = conn.setup().resource_id_mask;
        // The reply thread: waits for each reply in turn (the server
        // answers in order) and wakes the compositor with them.
        let (reply_tx, replies) = smithay::reexports::calloop::channel::channel();
        let (waiter, waits) = std::sync::mpsc::channel::<(u64, Vec<SequenceNumber>)>();
        let reader = conn.clone();
        std::thread::Builder::new().name("helix-xwm-replies".into()).spawn(move || {
            while let Ok((token, seqs)) = waits.recv() {
                let replies = seqs
                    .into_iter()
                    .map(|seq| match reader.wait_for_reply_or_raw_error(seq) {
                        Ok(ReplyOrError::Reply(buf)) => Some(buf),
                        _ => None,
                    })
                    .collect();
                if reply_tx.send(Reply { token, replies }).is_err() {
                    return;
                }
            }
        })?;
        let fd = conn.stream().as_fd().try_clone_to_owned()?;
        let mut xwm = Self {
            conn,
            atoms,
            root,
            check,
            client,
            active: Arc::new(AtomicU32::new(x11rb::NONE)),
            given: Arc::new(AtomicU32::new(x11rb::NONE)),
            focus_seq: Arc::new(AtomicU32::new(0)),
            id_mask,
            windows: HashMap::new(),
            pairing: pairing::Pairing::default(),
            client_list: Vec::new(),
            stacking: Vec::new(),
            selections,
            dnd,
            argb_format,
            waiter,
            pending: HashMap::new(),
            next_token: 0,
            queued: VecDeque::new(),
            published: (Vec::new(), Vec::new(), [0; 4]),
        };
        // Windows made before the window manager started.
        let conn = xwm.conn.clone();
        let tree = conn.query_tree(root)?.reply()?;
        for child in tree.children {
            if child == check || xwm.selections.is_own(child) {
                continue;
            }
            if let Ok(attrs) = conn.get_window_attributes(child)?.reply() {
                if attrs.class == WindowClass::INPUT_ONLY {
                    continue;
                }
                let geo = conn.get_geometry(child)?.reply()?;
                let win = xwm.add(child, attrs.override_redirect, geo.x.into(), geo.y.into(), geo.width.into(), geo.height.into());
                // Shown before anyone managed it (#234): managed now, as
                // if it had asked (its MapRequest went nowhere).
                if attrs.map_state == x11rb::protocol::xproto::MapState::VIEWABLE && !attrs.override_redirect {
                    win.state().viewable = true;
                    xwm.manage(&win, &mut Vec::new())?;
                }
            }
        }
        xwm.conn.flush()?;
        tracing::info!("Helix's X11 window manager is running");
        Ok((xwm, fd, replies))
    }

    pub fn client(&self) -> &Client {
        &self.client
    }

    /// The events waiting, without blocking. An error means Xwayland is
    /// gone.
    pub fn poll(&mut self) -> Result<Vec<Event>, ConnectionError> {
        let mut events = Vec::new();
        while let Some(event) = self.conn.poll_for_event()? {
            events.push(event);
        }
        Ok(events)
    }

    pub fn flush(&self) {
        let _ = self.conn.flush();
    }

    fn add(&mut self, id: XId, override_redirect: bool, x: i32, y: i32, w: i32, h: i32) -> XWin {
        let probe = XWin::new(id, &self.conn, self.atoms, self.root, Some(self.client.clone()), (self.active.clone(), self.given.clone(), self.focus_seq.clone()), override_redirect, Rectangle::default());
        let geometry = Rectangle::new((probe.x_to_logical(x), probe.x_to_logical(y)).into(), (probe.x_to_logical(w), probe.x_to_logical(h)).into());
        probe.state().last_configure = geometry;
        probe.state().x_request = [x, y, w, h];
        self.windows.insert(id, probe.clone());
        probe
    }

    /// The window with this id, if Helix's window manager knows it.
    pub fn window(&self, id: XId) -> Option<&XWin> {
        self.windows.get(&id)
    }

    /// Handles X events, in order: each after the replies the ones before
    /// it wait for (the rest when [`Xwm::resolve`] has them). It stops
    /// after the first that asks the compositor for something, so the
    /// compositor answers before the next is handled: call it again
    /// (with no new events) until it asks nothing.
    pub fn handle(&mut self, events: Vec<Event>) -> Vec<Action> {
        self.queued.extend(events);
        let mut actions = Vec::new();
        self.run(&mut actions);
        actions
    }

    /// Replies came: what waited for them. The X events after them go on
    /// with [`Xwm::handle`].
    pub fn resolve(&mut self, reply: Reply) -> Vec<Action> {
        let mut actions = Vec::new();
        if let Some(cont) = self.pending.remove(&reply.token) {
            if let Err(err) = cont(self, reply.replies, &mut actions) {
                self.log_failure(&err, "after a reply");
            }
            self.absorb();
        }
        let _ = self.conn.flush();
        actions
    }

    /// Whether X events wait for replies.
    pub fn waiting(&self) -> bool {
        !self.pending.is_empty()
    }

    fn run(&mut self, actions: &mut Vec<Action>) {
        while self.pending.is_empty() {
            let Some(event) = self.queued.pop_front() else { break };
            // A property changed again before this change was read: one
            // read, of the newest (titles change all the time).
            if let Event::PropertyNotify(e) = &event {
                if self.queued.iter().any(|q| matches!(q, Event::PropertyNotify(n) if n.window == e.window && n.atom == e.atom)) {
                    continue;
                }
            }
            let what = event_name(&event);
            match self.handle_inner(event) {
                Ok(mut more) => actions.append(&mut more),
                Err(err) => self.log_failure(&err, what),
            }
            self.absorb();
            if !actions.is_empty() {
                break;
            }
        }
        let _ = self.conn.flush();
    }

    /// Does `cont` with the replies to the requests `seqs` (sent already)
    /// when they come. X events wait until then.
    pub(super) fn after(&mut self, seqs: Vec<SequenceNumber>, cont: Cont) {
        let token = self.next_token;
        self.next_token += 1;
        let _ = self.conn.flush();
        self.pending.insert(token, cont);
        if self.waiter.send((token, seqs)).is_err() {
            tracing::warn!("the X11 window manager's reply thread is gone");
        }
    }

    /// What `selection` and `dnd` asked to do with replies.
    fn absorb(&mut self) {
        for (seqs, cont) in std::mem::take(&mut self.selections.later).into_iter().chain(std::mem::take(&mut self.dnd.later)) {
            self.after(seqs, cont);
        }
    }

    fn handle_inner(&mut self, event: Event) -> Result<Vec<Action>, ReplyOrIdError> {
        let mut actions = Vec::new();
        tracing::trace!(?event, "X11 event");
        match &event {
            Event::XfixesSelectionNotify(e) if e.selection == self.atoms.XdndSelection => {
                match self.dnd.owner_changed(e.owner) {
                    Some(true) => actions.push(Action::XDragOffered),
                    Some(false) => actions.push(Action::XDragGone),
                    None => {}
                }
                return Ok(actions);
            }
            Event::ClientMessage(e) if self.dnd.client_message(e, &mut self.selections)? => return Ok(actions),
            _ => {}
        }
        if self.selections.handle(&event, &mut actions)? {
            return Ok(actions);
        }
        match event {
            Event::CreateNotify(e) if e.parent == self.root && e.window != self.check => {
                // An id given out again: whatever was known under it is gone
                // (its window left the root without the window manager
                // seeing it destroyed).
                if self.windows.contains_key(&e.window) {
                    self.forget(e.window, &mut actions)?;
                }
                self.add(e.window, e.override_redirect, e.x.into(), e.y.into(), e.width.into(), e.height.into());
            }
            Event::DestroyNotify(e) => {
                // A Wayland drag over it, or dropped on it, ends (#230).
                self.dnd.window_destroyed(e.window, &mut self.selections);
                self.forget(e.window, &mut actions)?;
            }
            // A top-level window put into another window (XEmbed tray
            // icons, Wine switching a window between child and top level,
            // Java's embedded frames) is no longer one Helix manages; its
            // destruction won't reach the root. One put on the root becomes
            // a top-level window.
            Event::ReparentNotify(e) if e.event == self.root => {
                if e.parent == self.root {
                    if !self.windows.contains_key(&e.window) && e.window != self.check {
                        self.add(e.window, e.override_redirect, e.x.into(), e.y.into(), 1, 1);
                    }
                } else if self.windows.contains_key(&e.window) {
                    tracing::debug!(window = e.window, parent = e.parent, "X11 window reparented away from the root");
                    self.forget(e.window, &mut actions)?;
                }
            }
            Event::MapRequest(e) => self.map_request(e.window, &mut actions)?,
            Event::MapNotify(e) => {
                let Some(win) = self.windows.get(&e.window).cloned() else { return Ok(actions) };
                // The flag counts as it is when the window is shown: clients
                // change it after creating the window, both ways.
                {
                    let mut state = win.state();
                    state.viewable = true;
                    state.override_redirect = e.override_redirect;
                }
                tracing::debug!(window = e.window, override_redirect = e.override_redirect, "X11 window shown");
                if e.override_redirect {
                    // Where it is and what it is, then shown.
                    let geo = keep(self.conn.get_geometry(e.window)?);
                    let asked = props::request_all(&self.conn, &self.atoms, e.window)?;
                    let (atoms, seqs): (Vec<u32>, Vec<SequenceNumber>) = asked.into_iter().unzip();
                    self.after(
                        std::iter::once(geo).chain(seqs).collect(),
                        Box::new(move |xwm, replies, actions| {
                            let mut replies = replies.into_iter();
                            let Some(geo) = parse::<x11rb::protocol::xproto::GetGeometryReply>(replies.next().flatten()) else { return Ok(()) };
                            win.state().last_configure = Rectangle::new((win.x_to_logical(geo.x.into()), win.x_to_logical(geo.y.into())).into(), (win.x_to_logical(geo.width.into()), win.x_to_logical(geo.height.into())).into());
                            props::apply_all(&xwm.atoms, &win, &atoms, replies);
                            actions.push(Action::MappedOverride(win));
                            Ok(())
                        }),
                    );
                } else if !win.state().managed && !win.state().input_only {
                    // Shown but not managed: made managed after it was
                    // created and mapped while it was override-redirect, or
                    // shown and withdrawn faster than the window manager
                    // caught up (the withdrawal handled after the last map,
                    // Zoom's toolbar). It is shown, so it is managed.
                    self.manage(&win, &mut actions)?;
                }
            }
            Event::UnmapNotify(e) => {
                let Some(win) = self.windows.get(&e.window).cloned() else { return Ok(actions) };
                if e.response_type & 0x80 != 0 {
                    // A synthetic UnmapNotify is a withdraw request (ICCCM
                    // 4.1.4), also when it comes before the window manager's
                    // own map shows (mapped and withdrawn at once); after
                    // the client unmapped the window itself it is no news.
                    let pending = {
                        let s = win.state();
                        (s.managed || s.viewable) && !s.override_redirect
                    };
                    if pending {
                        self.conn.unmap_window(e.window)?;
                        self.conn.flush()?;
                    }
                    return Ok(actions);
                }
                if e.event != self.root {
                    return Ok(actions);
                }
                self.unmapped(&win, &mut actions)?;
            }
            Event::ConfigureRequest(e) => self.configure_request(e, &mut actions)?,
            Event::ConfigureNotify(e) if e.event == self.root => {
                if let Some(win) = self.windows.get(&e.window).cloned() {
                    let rect = Rectangle::new((win.x_to_logical(e.x.into()), win.x_to_logical(e.y.into())).into(), (win.x_to_logical(e.width.into()), win.x_to_logical(e.height.into())).into());
                    let (or, viewable) = {
                        let mut state = win.state();
                        if state.override_redirect || !state.managed {
                            state.last_configure = rect;
                        }
                        (state.override_redirect, state.viewable)
                    };
                    if or && viewable {
                        actions.push(Action::OverrideConfigured(win, rect));
                    }
                }
            }
            Event::PropertyNotify(e) => {
                let Some(win) = self.windows.get(&e.window).cloned() else { return Ok(actions) };
                let Some(seq) = props::request(&self.conn, &self.atoms, e.window, e.atom)? else { return Ok(actions) };
                let atom = e.atom;
                self.after(
                    vec![seq],
                    Box::new(move |xwm, replies, actions| {
                        props::apply_one(&xwm.atoms, &win, atom, replies.into_iter().next().flatten());
                        if atom == xwm.atoms.WM_TRANSIENT_FOR {
                            xwm.break_transient_cycle(&win);
                        }
                        if atom == xwm.atoms.WM_HINTS {
                            actions.push(Action::HintsChanged(win));
                        } else if (atom == xwm.atoms._MOTIF_WM_HINTS || atom == xwm.atoms._NET_WM_WINDOW_TYPE) && win.state().managed {
                            actions.push(Action::DecorationsChanged(win));
                        }
                        Ok(())
                    }),
                );
            }
            Event::ClientMessage(e) => self.client_message(e, &mut actions)?,
            Event::FocusIn(e) => self.focus_in(e, &mut actions)?,
            Event::SyncAlarmNotify(e) => {
                if let Some(win) = self.windows.values().find(|w| w.state().sync.alarm == e.alarm).cloned() {
                    win.sync_done()?;
                }
            }
            Event::Error(e) => self.log_x_error(&e),
            _ => {}
        }
        Ok(actions)
    }

    /// The X focus moved (ICCCM 4.1.7, EWMH `_NET_ACTIVE_WINDOW`). Focus
    /// events of keyboard grabs (menus) and of the window under the
    /// pointer while the focus follows it (detail Pointer) are no
    /// activation. Focus on nothing or on the pointer root: no X11 window
    /// is active (Wine locks the mouse on the active window). An app
    /// moving the focus among its own windows (Steam, Zoom) keeps it
    /// there, and that window is the active one.
    fn focus_in(&mut self, e: x11rb::protocol::xproto::FocusInEvent, actions: &mut Vec<Action>) -> Result<(), ReplyOrIdError> {
        use x11rb::protocol::xproto::{NotifyDetail, NotifyMode};
        if matches!(e.mode, NotifyMode::GRAB | NotifyMode::UNGRAB) || e.detail == NotifyDetail::POINTER {
            return Ok(());
        }
        // From before the window manager's own last focus change (the
        // server's revert when the focused window went away, handled
        // after Helix focused the next one): stale.
        let ours = self.focus_seq.load(std::sync::atomic::Ordering::Relaxed) as u16;
        if (ours.wrapping_sub(e.sequence) as i16) > 0 {
            return Ok(());
        }
        if e.event == self.root {
            // Focus on nothing for a window that takes no input (#356):
            // that window is the active one.
            let given = self.given.load(std::sync::atomic::Ordering::Relaxed);
            if e.detail == NotifyDetail::NONE && self.windows.get(&given).is_some_and(|w| w.takes_no_input()) {
                return Ok(());
            }
            if matches!(e.detail, NotifyDetail::NONE | NotifyDetail::POINTER_ROOT) {
                self.set_active(x11rb::NONE)?;
            }
            return Ok(());
        }
        let Some(win) = self.windows.get(&e.event) else { return Ok(()) };
        if win.state().override_redirect || !win.state().managed {
            return Ok(());
        }
        let given = self.given.load(std::sync::atomic::Ordering::Relaxed);
        if e.event == given {
            return Ok(());
        }
        let mask = !self.id_mask;
        if given != x11rb::NONE && given & mask == e.event & mask {
            self.given.store(e.event, std::sync::atomic::Ordering::Relaxed);
            self.set_active(e.event)?;
            actions.push(Action::AppFocused(win.clone()));
        }
        Ok(())
    }

    /// `_NET_ACTIVE_WINDOW`, rewritten only when it changes.
    fn set_active(&self, id: XId) -> Result<(), ReplyOrIdError> {
        if self.active.swap(id, std::sync::atomic::Ordering::Relaxed) != id {
            self.conn.change_property32(PropMode::REPLACE, self.root, self.atoms._NET_ACTIVE_WINDOW, AtomEnum::WINDOW, &[id])?;
            self.conn.flush()?;
        }
        Ok(())
    }

    /// The keyboard went to something that isn't one of its windows (a
    /// Wayland window, or nothing): the X focus goes to the pointer root,
    /// not to None, so X11 apps can still grab the keyboard (dmenu).
    pub fn focus_elsewhere(&self) {
        if self.given.swap(x11rb::NONE, std::sync::atomic::Ordering::Relaxed) == x11rb::NONE {
            return;
        }
        let pointer_root = u32::from(x11rb::protocol::xproto::InputFocus::POINTER_ROOT);
        if let Ok(cookie) = self.conn.set_input_focus(x11rb::protocol::xproto::InputFocus::POINTER_ROOT, pointer_root, x11rb::CURRENT_TIME) {
            self.focus_seq.store(cookie.sequence_number() as u32, std::sync::atomic::Ordering::Relaxed);
        }
        let _ = self.conn.flush();
    }

    fn map_request(&mut self, id: XId, actions: &mut Vec<Action>) -> Result<(), ReplyOrIdError> {
        let _ = actions;
        let attrs = keep(self.conn.get_window_attributes(id)?);
        let geo = keep(self.conn.get_geometry(id)?);
        self.after(
            vec![attrs, geo],
            Box::new(move |xwm, replies, actions| {
                let mut replies = replies.into_iter();
                let attrs = parse::<x11rb::protocol::xproto::GetWindowAttributesReply>(replies.next().flatten());
                let geo = parse::<x11rb::protocol::xproto::GetGeometryReply>(replies.next().flatten());
                match (attrs, geo) {
                    (Some(attrs), Some(geo)) => xwm.map_requested(id, attrs, geo, actions),
                    _ => Ok(()),
                }
            }),
        );
        Ok(())
    }

    fn map_requested(&mut self, id: XId, attrs: x11rb::protocol::xproto::GetWindowAttributesReply, geo: x11rb::protocol::xproto::GetGeometryReply, actions: &mut Vec<Action>) -> Result<(), ReplyOrIdError> {
        // Input-only windows show nothing and are not managed.
        if attrs.class == WindowClass::INPUT_ONLY {
            if let Some(w) = self.windows.get(&id) {
                w.state().input_only = true;
            }
            self.conn.map_window(id)?;
            self.conn.flush()?;
            return Ok(());
        }
        let win = match self.windows.get(&id) {
            Some(w) => w.clone(),
            None => self.add(id, attrs.override_redirect, geo.x.into(), geo.y.into(), geo.width.into(), geo.height.into()),
        };
        win.state().override_redirect = attrs.override_redirect;
        if attrs.override_redirect {
            self.conn.map_window(id)?;
            self.conn.flush()?;
            return Ok(());
        }
        if win.state().managed {
            // Asked again while shown (some toolkits do): it is already.
            self.conn.map_window(id)?;
            self.conn.flush()?;
            return Ok(());
        }
        self.manage(&win, actions)
    }

    /// Starts managing a window the client wants shown: its properties
    /// (and the states it set before mapping), then the compositor
    /// decides where it goes and maps it ([`XWin::set_mapped`]).
    fn manage(&mut self, win: &XWin, actions: &mut Vec<Action>) -> Result<(), ReplyOrIdError> {
        let _ = actions;
        self.conn.change_window_attributes(win.window_id(), &ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE | EventMask::FOCUS_CHANGE))?;
        let asked = props::request_all(&self.conn, &self.atoms, win.window_id())?;
        let (atoms, seqs): (Vec<u32>, Vec<SequenceNumber>) = asked.into_iter().unzip();
        let win = win.clone();
        self.after(
            seqs,
            Box::new(move |xwm, replies, actions| {
                props::apply_all(&xwm.atoms, &win, &atoms, replies);
                xwm.break_transient_cycle(&win);
                {
                    let mut state = win.state();
                    state.managed = true;
                    // Merged into its states now: later messages are acted on.
                    state.premap_state.clear();
                    state.premap_desktop = None;
                }
                tracing::debug!(window = win.window_id(), class = %win.class(), title = %win.title(), kind = ?win.window_type(), "managing an X11 window");
                actions.push(Action::MapRequest(win));
                xwm.log_table("managed");
                Ok(())
            }),
        );
        Ok(())
    }

    /// The compositor shows a managed window (true) or stops (false).
    pub fn set_mapped(&mut self, win: &XWin, mapped: bool) -> Result<(), ConnectionError> {
        let id = win.window_id();
        if mapped {
            // Iconic for a window that starts minimized (hidden before it
            // is shown; #288): it never sees itself Normal first.
            let states: Vec<u32> = win.state().net_state.iter().copied().collect();
            let wm_state = if states.contains(&self.atoms._NET_WM_STATE_HIDDEN) { 3 } else { 1 };
            self.conn.change_property32(PropMode::REPLACE, id, self.atoms.WM_STATE, self.atoms.WM_STATE, &[wm_state, x11rb::NONE])?;
            self.conn.change_property32(PropMode::REPLACE, id, self.atoms._NET_WM_STATE, AtomEnum::ATOM, &states)?;
            let a = &self.atoms;
            let allowed = [
                a._NET_WM_ACTION_MOVE,
                a._NET_WM_ACTION_RESIZE,
                a._NET_WM_ACTION_MINIMIZE,
                a._NET_WM_ACTION_MAXIMIZE_HORZ,
                a._NET_WM_ACTION_MAXIMIZE_VERT,
                a._NET_WM_ACTION_FULLSCREEN,
                a._NET_WM_ACTION_CLOSE,
                a._NET_WM_ACTION_ABOVE,
                a._NET_WM_ACTION_CHANGE_DESKTOP,
            ];
            self.conn.change_property32(PropMode::REPLACE, id, a._NET_WM_ALLOWED_ACTIONS, AtomEnum::ATOM, &allowed)?;
            self.conn.map_window(id)?;
            win.state().mapping = true;
            // It got the keyboard before it was mapped (placed and focused
            // first, so it is shown where it stays).
            if self.given.load(std::sync::atomic::Ordering::Relaxed) == id {
                win.focus()?;
            }
            if !self.client_list.contains(&id) {
                self.client_list.push(id);
            }
            self.stacking.retain(|w| *w != id);
            self.stacking.push(id);
            self.publish_lists()?;
        } else {
            self.conn.unmap_window(id)?;
        }
        self.conn.flush()
    }

    fn unmapped(&mut self, win: &XWin, actions: &mut Vec<Action>) -> Result<(), ReplyOrIdError> {
        let id = win.window_id();
        let (managed, or) = {
            let mut state = win.state();
            let was = (state.managed, state.override_redirect);
            state.viewable = false;
            state.mapping = false;
            state.managed = false;
            // Xwayland makes a new surface (and serial) when it is shown again.
            state.wl_surface = None;
            // Written again when it is shown again.
            state.desktop = None;
            was
        };
        self.pairing.unpair(id);
        if managed {
            // Withdrawn (ICCCM 4.1.3.1), and its EWMH states go (EWMH
            // "_NET_WM_STATE": removed when the window is withdrawn).
            self.conn.change_property32(PropMode::REPLACE, id, self.atoms.WM_STATE, self.atoms.WM_STATE, &[0, x11rb::NONE])?;
            self.conn.delete_property(id, self.atoms._NET_WM_STATE)?;
            // As `_NET_WM_DESKTOP` (EWMH; mutter): a window shown again
            // starts where it asks then, not where it was (#279).
            self.conn.delete_property(id, self.atoms._NET_WM_DESKTOP)?;
            win.state().net_state.clear();
            self.unlist(id)?;
            tracing::debug!(window = id, class = %win.class(), "X11 window withdrawn");
            actions.push(Action::Unmapped(win.clone()));
            self.log_table("withdrawn");
        } else if or {
            actions.push(Action::Unmapped(win.clone()));
        }
        self.conn.flush()?;
        Ok(())
    }

    /// A window is gone for the window manager (destroyed, or no longer
    /// a child of the root): everything known about it goes, and the
    /// compositor forgets it.
    fn forget(&mut self, id: XId, actions: &mut Vec<Action>) -> Result<(), ReplyOrIdError> {
        let Some(win) = self.windows.remove(&id) else { return Ok(()) };
        win.state().destroyed = true;
        let alarm = std::mem::take(&mut win.state().sync.alarm);
        if alarm != 0 {
            x11rb::protocol::sync::ConnectionExt::sync_destroy_alarm(&*self.conn, alarm)?;
        }
        self.unlist(id)?;
        self.pairing.unpair(id);
        actions.push(Action::Destroyed(win));
        self.log_table("gone");
        Ok(())
    }

    fn unlist(&mut self, id: XId) -> Result<(), ConnectionError> {
        let before = self.client_list.len() + self.stacking.len();
        self.client_list.retain(|w| *w != id);
        self.stacking.retain(|w| *w != id);
        if before != self.client_list.len() + self.stacking.len() {
            self.publish_lists()?;
        }
        Ok(())
    }

    fn publish_lists(&self) -> Result<(), ConnectionError> {
        self.conn.change_property32(PropMode::REPLACE, self.root, self.atoms._NET_CLIENT_LIST, AtomEnum::WINDOW, &self.client_list)?;
        self.conn.change_property32(PropMode::REPLACE, self.root, self.atoms._NET_CLIENT_LIST_STACKING, AtomEnum::WINDOW, &self.stacking)?;
        Ok(())
    }

    /// Stacks the managed windows in `order` (top to bottom) each right
    /// below the one before it, leaving the first where it is (so
    /// override-redirect menus above it stay there). Windows not in
    /// `order` keep their place relative to each other, below. Nothing is
    /// sent when the order is already right.
    pub fn restack(&mut self, order: &[XId]) -> Result<(), ConnectionError> {
        let order: Vec<XId> = order.iter().copied().filter(|id| self.stacking.contains(id)).collect();
        let mut wanted: Vec<XId> = self.stacking.iter().copied().filter(|id| !order.contains(id)).collect();
        wanted.extend(order.iter().rev());
        if wanted == self.stacking {
            return Ok(());
        }
        for pair in order.windows(2) {
            self.conn.configure_window(pair[1], &ConfigureWindowAux::new().sibling(pair[0]).stack_mode(StackMode::BELOW))?;
        }
        self.stacking = wanted;
        self.publish_lists()?;
        self.conn.flush()
    }

    /// Puts a managed window on top of the other managed ones: right
    /// above the topmost, so override-redirect menus stay above it.
    pub fn raise(&mut self, win: &XWin) -> Result<(), ConnectionError> {
        let id = win.window_id();
        // Not managed, or on top already: nothing changes (no restack for
        // pagers to wake up to).
        if !self.stacking.contains(&id) || self.stacking.last() == Some(&id) {
            return Ok(());
        }
        let top = self.stacking.iter().rev().find(|w| **w != id).copied();
        let aux = match top {
            Some(sibling) => ConfigureWindowAux::new().sibling(sibling).stack_mode(StackMode::ABOVE),
            None => ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
        };
        self.conn.configure_window(id, &aux)?;
        self.stacking.retain(|w| *w != id);
        self.stacking.push(id);
        self.publish_lists()?;
        self.conn.flush()
    }

    fn configure_request(&mut self, e: ConfigureRequestEvent, actions: &mut Vec<Action>) -> Result<(), ReplyOrIdError> {
        use x11rb::protocol::xproto::ConfigWindow as C;
        let Some(win) = self.windows.get(&e.window).cloned() else {
            // Not one we know: let it have what it asks.
            self.conn.configure_window(e.window, &ConfigureWindowAux::from_configure_request(&e))?;
            self.conn.flush()?;
            return Ok(());
        };
        let (managed, or) = {
            let mut s = win.state();
            // What it asks for, in its own pixels (#233).
            for (i, flag, v) in [(0, C::X, i32::from(e.x)), (1, C::Y, i32::from(e.y)), (2, C::WIDTH, i32::from(e.width)), (3, C::HEIGHT, i32::from(e.height))] {
                if e.value_mask.contains(flag) {
                    s.x_request[i] = v;
                }
            }
            (s.managed, s.override_redirect)
        };
        if !managed || or {
            // Not shown yet (or placing itself): it may set what it likes;
            // Helix decides once it is mapped. Stacking requests of
            // unmanaged windows go through too.
            self.conn.configure_window(e.window, &ConfigureWindowAux::from_configure_request(&e))?;
            self.conn.flush()?;
            let mut state = win.state();
            let mut rect = state.last_configure;
            if e.value_mask.contains(C::X) {
                rect.loc.x = win.x_to_logical(e.x.into());
            }
            if e.value_mask.contains(C::Y) {
                rect.loc.y = win.x_to_logical(e.y.into());
            }
            if e.value_mask.contains(C::WIDTH) {
                rect.size.w = win.x_to_logical(e.width.into());
            }
            if e.value_mask.contains(C::HEIGHT) {
                rect.size.h = win.x_to_logical(e.height.into());
            }
            state.last_configure = rect;
            return Ok(());
        }
        let pick = |flag: C, v: i32| e.value_mask.contains(flag).then(|| win.x_to_logical(v));
        let (x, y, w, h) = (pick(C::X, e.x.into()), pick(C::Y, e.y.into()), pick(C::WIDTH, e.width.into()), pick(C::HEIGHT, e.height.into()));
        if x.is_none() && y.is_none() && w.is_none() && h.is_none() {
            // Only a stacking change, or nothing: answered all the same
            // (ICCCM 4.1.5), with where the window is.
            win.configure(None)?;
            return Ok(());
        }
        actions.push(Action::ConfigureRequest { window: win, x, y, w, h });
        Ok(())
    }

    fn client_message(&mut self, e: x11rb::protocol::xproto::ClientMessageEvent, actions: &mut Vec<Action>) -> Result<(), ReplyOrIdError> {
        let a = self.atoms;
        let data = e.data.as_data32();
        if e.window == self.root && e.type_ == a._NET_CURRENT_DESKTOP {
            actions.push(Action::SwitchDesktop(data[0]));
            return Ok(());
        }
        let Some(win) = self.windows.get(&e.window).cloned() else { return Ok(()) };
        if e.type_ == a.WL_SURFACE_SERIAL {
            let serial = u64::from(data[0]) | (u64::from(data[1]) << 32);
            self.window_serial(&win, serial, actions);
        } else if e.type_ == a._NET_WM_STATE {
            let managed = win.state().managed;
            let action = data[0];
            for atom in [data[1], data[2]] {
                if atom == x11rb::NONE {
                    continue;
                }
                let on = match action {
                    0 => false,
                    1 => true,
                    2 => !win.state().net_state.contains(&atom),
                    _ => continue,
                };
                if !managed {
                    // Before it is shown the client's word goes, for the
                    // states a client may set.
                    if !a.client_state(atom) {
                        continue;
                    }
                    // Kept apart too: the property, read when it is
                    // managed, would otherwise replace it (#276). An add or
                    // remove outdoes what came before for that state;
                    // toggles, any client's to send, are kept to 32.
                    {
                        let mut state = win.state();
                        if action != 2 {
                            state.premap_state.retain(|(a, _)| *a != atom);
                        }
                        if state.premap_state.len() >= 32 {
                            state.premap_state.remove(0);
                        }
                        state.premap_state.push((atom, action));
                    }
                    if on {
                        win.state().net_state.insert(atom);
                    } else {
                        win.state().net_state.remove(&atom);
                    }
                    continue;
                }
                if atom == a._NET_WM_STATE_FULLSCREEN {
                    actions.push(Action::Fullscreen(win.clone(), on));
                } else if atom == a._NET_WM_STATE_MAXIMIZED_HORZ || atom == a._NET_WM_STATE_MAXIMIZED_VERT {
                    // Both in one message count once.
                    if !actions.iter().any(|x| matches!(x, Action::Maximize(w, _) if *w == win)) {
                        actions.push(Action::Maximize(win.clone(), on));
                    }
                } else if atom == a._NET_WM_STATE_ABOVE {
                    actions.push(Action::Above(win.clone(), on));
                } else if atom == a._NET_WM_STATE_MODAL {
                    actions.push(Action::Modal(win.clone(), on));
                } else if atom == a._NET_WM_STATE_SKIP_TASKBAR || atom == a._NET_WM_STATE_SKIP_PAGER {
                    if on {
                        win.change_state(&[atom], &[])?;
                    } else {
                        win.change_state(&[], &[atom])?;
                    }
                }
            }
        } else if e.type_ == a._NET_ACTIVE_WINDOW {
            let current = self.windows.get(&data[2]).cloned();
            actions.push(Action::Activate { window: win, source: data[0], current });
        } else if e.type_ == a.WM_CHANGE_STATE {
            if data[0] == 3 && win.state().managed {
                actions.push(Action::Minimize(win));
            }
        } else if e.type_ == a._NET_WM_MOVERESIZE {
            // EWMH directions: 0 top-left … 7 left, 8 move, 9 resize and 10
            // move with the keyboard, 11 cancel.
            let edges = [5, 1, 9, 8, 10, 2, 6, 4];
            match data[2] {
                8 => actions.push(Action::Move(win)),
                d @ 0..=7 => actions.push(Action::Resize(win, edges[d as usize])),
                9 => actions.push(Action::KeyboardResize(win)),
                10 => actions.push(Action::KeyboardMove(win)),
                11 => actions.push(Action::CancelMoveResize(win)),
                _ => {}
            }
        } else if e.type_ == a._NET_CLOSE_WINDOW {
            actions.push(Action::Close(win));
        } else if e.type_ == a._NET_REQUEST_FRAME_EXTENTS {
            if win.state().managed {
                actions.push(Action::RequestFrameExtents(win));
            } else {
                // Not shown yet: what it is (its type, Motif hints) decides
                // whether Helix will draw its title bar.
                let asked = props::request_all(&self.conn, &self.atoms, win.window_id())?;
                let (atoms, seqs): (Vec<u32>, Vec<SequenceNumber>) = asked.into_iter().unzip();
                self.after(
                    seqs,
                    Box::new(move |xwm, replies, actions| {
                        props::apply_all(&xwm.atoms, &win, &atoms, replies);
                        actions.push(Action::RequestFrameExtents(win));
                        Ok(())
                    }),
                );
            }
        } else if e.type_ == a._NET_WM_DESKTOP {
            if win.state().managed {
                actions.push(Action::MoveToDesktop(win, data[0]));
            } else {
                // Before it is shown: where it starts, over the property
                // read when it is managed (#279).
                let mut state = win.state();
                state.premap_desktop = Some(data[0]);
                state.initial_desktop = Some(data[0]);
            }
        } else if e.type_ == a._NET_WM_FULLSCREEN_MONITORS {
            self.fullscreen_monitors(win, [data[0], data[1], data[2], data[3]])?;
        }
        Ok(())
    }

    /// `_NET_WM_FULLSCREEN_MONITORS` (EWMH): the monitors a window's full
    /// screen spans, by Xinerama index (top, bottom, left, right), asked
    /// before it is full screen or while it is. The indices are the X
    /// server's: Xwayland lists its outputs in the order it was told of
    /// them (the order Helix advertised its `wl_output`s), whatever their
    /// places or which is primary, so they are looked up in its Xinerama
    /// list rather than in Helix's outputs. Kept as the rectangles they
    /// were then, and published back on the window (EWMH: the window
    /// manager keeps the property up to date). One naming no monitor
    /// drops them (as mutter): full screen is on its own monitor again.
    fn fullscreen_monitors(&mut self, win: XWin, indices: [u32; 4]) -> Result<(), ReplyOrIdError> {
        use x11rb::protocol::xinerama::{ConnectionExt as _, QueryScreensReply};
        let seq = keep(self.conn.xinerama_query_screens()?);
        self.after(
            vec![seq],
            Box::new(move |xwm, replies, actions| {
                if win.state().destroyed {
                    return Ok(());
                }
                let screens = parse::<QueryScreensReply>(replies.into_iter().next().flatten()).map(|r| r.screen_info).unwrap_or_default();
                let rects: Option<Vec<[i32; 4]>> = indices
                    .iter()
                    .map(|i| screens.get(*i as usize).map(|s| [s.x_org.into(), s.y_org.into(), s.width.into(), s.height.into()]))
                    .collect();
                let id = win.window_id();
                let monitors = rects.map(|r| [r[0], r[1], r[2], r[3]]);
                match monitors {
                    Some(_) => {
                        xwm.conn.change_property32(PropMode::REPLACE, id, xwm.atoms._NET_WM_FULLSCREEN_MONITORS, AtomEnum::CARDINAL, &indices)?;
                    }
                    None => {
                        tracing::debug!(window = id, ?indices, monitors = screens.len(), "full-screen monitors that aren't there: dropped");
                        xwm.conn.delete_property(id, xwm.atoms._NET_WM_FULLSCREEN_MONITORS)?;
                    }
                }
                tracing::debug!(window = id, ?indices, ?monitors, "full-screen monitors");
                win.state().fullscreen_monitors = monitors;
                if win.state().managed {
                    actions.push(Action::FullscreenMonitors(win));
                }
                Ok(())
            }),
        );
        Ok(())
    }

    /// A window was given a serial (Xwayland's `WL_SURFACE_SERIAL`): pair
    /// it with the surface that commits the same one, whichever comes
    /// first ([`pairing::Pairing`]).
    fn window_serial(&mut self, win: &XWin, serial: u64, actions: &mut Vec<Action>) {
        match self.pairing.window_serial(win.window_id(), serial, |s| s.is_alive()) {
            Some(surface) => self.associate(win, surface, actions),
            None => tracing::debug!(window = win.window_id(), serial, "X11 window given a serial; not paired yet"),
        }
    }

    /// A surface of Xwayland's committed with a serial
    /// (`xwayland_surface_v1.set_serial`).
    pub fn surface_serial(&mut self, surface: &WlSurface, serial: u64) -> Vec<Action> {
        let mut actions = Vec::new();
        if !window::from_client(surface, &self.client) {
            return actions;
        }
        let paired = self.pairing.surface_serial(surface, serial, |s| s.is_alive());
        if let Some(win) = paired.and_then(|id| self.windows.get(&id).cloned()) {
            self.associate(&win, surface.clone(), &mut actions);
        }
        actions
    }

    fn associate(&mut self, win: &XWin, surface: WlSurface, actions: &mut Vec<Action>) {
        tracing::debug!(window = win.window_id(), surface = ?surface.id(), "X11 window paired with its surface");
        win.state().wl_surface = Some(surface);
        actions.push(Action::Associated(win.clone()));
    }

    /// `WM_TRANSIENT_FOR` chains that loop back are cut where they close.
    fn break_transient_cycle(&self, win: &XWin) {
        let mut seen = vec![win.window_id()];
        let mut next = win.transient_for();
        while let Some(id) = next {
            if seen.contains(&id) {
                tracing::debug!(window = win.window_id(), "WM_TRANSIENT_FOR loops; ignored");
                win.state().transient_for = None;
                return;
            }
            seen.push(id);
            next = self.windows.get(&id).and_then(|w| w.transient_for());
        }
    }

    /// Gives a window the X input focus (as its input model asks).
    pub fn focus(&self, win: &XWin) {
        if let Err(err) = win.focus() {
            tracing::debug!(%err, "cannot focus the X11 window");
        }
    }

    /// The root window's cursor, which X11 windows without one of their
    /// own show: `pixels` as 32-bit ARGB (B, G, R, A in memory,
    /// premultiplied), `size` and `hotspot` in X pixels (#171).
    pub fn set_cursor(&self, pixels: &[u8], size: (u16, u16), hotspot: (u16, u16)) -> Result<(), ReplyOrIdError> {
        use x11rb::protocol::render::{ConnectionExt as _, CreatePictureAux};
        use x11rb::protocol::xproto::{CreateGCAux, ImageFormat};
        let (w, h) = size;
        if pixels.len() < usize::from(w) * usize::from(h) * 4 || w == 0 || h == 0 {
            return Ok(());
        }
        let Some(format) = self.argb_format else { return Ok(()) };
        let pixmap = self.conn.generate_id()?;
        self.conn.create_pixmap(32, pixmap, self.root, w, h)?;
        let gc = self.conn.generate_id()?;
        self.conn.create_gc(gc, pixmap, &CreateGCAux::new())?;
        self.conn.put_image(ImageFormat::Z_PIXMAP, pixmap, gc, w, h, 0, 0, 0, 32, &pixels[..usize::from(w) * usize::from(h) * 4])?;
        let picture = self.conn.generate_id()?;
        self.conn.render_create_picture(picture, pixmap, format, &CreatePictureAux::new())?;
        let cursor = self.conn.generate_id()?;
        self.conn.render_create_cursor(cursor, picture, hotspot.0, hotspot.1)?;
        self.conn.change_window_attributes(self.root, &ChangeWindowAttributesAux::new().cursor(cursor))?;
        self.conn.free_cursor(cursor)?;
        self.conn.render_free_picture(picture)?;
        self.conn.free_gc(gc)?;
        self.conn.free_pixmap(pixmap)?;
        self.conn.flush()?;
        Ok(())
    }

    /// When a resize waiting for an app's redraw (`_NET_WM_SYNC_REQUEST`)
    /// goes anyway, the earliest.
    pub fn sync_deadline(&self) -> Option<std::time::Instant> {
        self.windows.values().filter_map(XWin::sync_deadline).min()
    }

    /// Resizes that waited long enough for an app's redraw go.
    pub fn sync_expired(&self) {
        let now = std::time::Instant::now();
        for win in self.windows.values() {
            if let Err(err) = win.sync_expired(now) {
                tracing::debug!(%err, "cannot resize an X11 window");
            }
        }
    }

    pub fn windows(&self) -> impl Iterator<Item = &XWin> {
        self.windows.values()
    }

    /// Xwayland's scale: X11 pixels per Helix logical pixel.
    fn scale(&self) -> f64 {
        window::client_scale(Some(&self.client))
    }

    fn rect_to_x(&self, r: Rectangle<i32, Logical>) -> [u32; 4] {
        let s = self.scale();
        let x = |v: i32| (f64::from(v) * s).round().max(0.0) as u32;
        [x(r.loc.x), x(r.loc.y), x(r.size.w), x(r.size.h)]
    }

    /// The area apps may cover (EWMH `_NET_WORKAREA`, for each workspace,
    /// and GTK's `_GTK_WORKAREAS_D0`, for each monitor): Qt's
    /// `availableGeometry`, Java's screen insets and Wine's work area are
    /// read from it. `area` spans the monitors' areas; `areas` are each
    /// monitor's (logical coordinates).
    pub fn set_work_area(&mut self, area: Rectangle<i32, Logical>, areas: &[Rectangle<i32, Logical>], desktops: u32) -> Result<(), ConnectionError> {
        let one = self.rect_to_x(area);
        let all: Vec<u32> = (0..desktops.max(1)).flat_map(|_| one).collect();
        let each: Vec<u32> = areas.iter().flat_map(|r| self.rect_to_x(*r)).collect();
        if self.published.0 == all && self.published.1 == each {
            return Ok(());
        }
        self.conn.change_property32(PropMode::REPLACE, self.root, self.atoms._NET_WORKAREA, AtomEnum::CARDINAL, &all)?;
        self.conn.change_property32(PropMode::REPLACE, self.root, self.atoms._GTK_WORKAREAS_D0, AtomEnum::CARDINAL, &each)?;
        self.published.0 = all;
        self.published.1 = each;
        self.conn.flush()
    }

    /// The workspaces (EWMH desktops): how many, and which is shown.
    pub fn set_desktops(&mut self, count: u32, current: u32, screen: Rectangle<i32, Logical>) -> Result<(), ConnectionError> {
        let [_, _, w, h] = self.rect_to_x(screen);
        let count = count.max(1);
        let current = current.min(count - 1);
        if self.published.2 == [count, current, w, h] {
            return Ok(());
        }
        self.published.2 = [count, current, w, h];
        self.conn.change_property32(PropMode::REPLACE, self.root, self.atoms._NET_NUMBER_OF_DESKTOPS, AtomEnum::CARDINAL, &[count])?;
        self.conn.change_property32(PropMode::REPLACE, self.root, self.atoms._NET_CURRENT_DESKTOP, AtomEnum::CARDINAL, &[current])?;
        self.conn.change_property32(PropMode::REPLACE, self.root, self.atoms._NET_DESKTOP_GEOMETRY, AtomEnum::CARDINAL, &[w, h])?;
        let viewports: Vec<u32> = (0..count).flat_map(|_| [0, 0]).collect();
        self.conn.change_property32(PropMode::REPLACE, self.root, self.atoms._NET_DESKTOP_VIEWPORT, AtomEnum::CARDINAL, &viewports)?;
        self.conn.flush()
    }

    /// Xwayland went away (it crashed): a Wayland drag dropped on an X11
    /// window can't finish any more, and is cancelled.
    pub fn xwayland_gone(&mut self) {
        self.dnd.xwayland_gone(&mut self.selections);
    }

    /// A Wayland copy (its types), or none, for `selection`.
    pub fn set_selection(&mut self, selection: smithay::wayland::selection::SelectionTarget, types: Option<Vec<String>>) {
        if let Err(err) = self.selections.set_wayland(selection, types) {
            tracing::warn!(%err, ?selection, "cannot offer the selection to X11");
        }
        self.absorb();
    }

    /// A Wayland app pastes the X11 selection as `mime` into `fd`.
    pub fn receive_selection(&mut self, selection: smithay::wayland::selection::SelectionTarget, mime: &str, fd: OwnedFd) -> Vec<Action> {
        let mut actions = Vec::new();
        if let Err(err) = self.selections.receive(selection, mime, fd, &mut actions) {
            tracing::warn!(%err, ?selection, "cannot paste the X11 selection");
        }
        self.absorb();
        actions
    }

    /// A transfer's pipe is ready: whether to keep watching it.
    pub fn selection_ready(&mut self, id: u64) -> (bool, Vec<Action>) {
        let mut actions = Vec::new();
        let keep = self.selections.ready(id, &mut actions);
        self.absorb();
        (keep, actions)
    }

    /// When the next stalled transfer (or an X11 drag that doesn't
    /// finish) gives up.
    pub fn selection_deadline(&self) -> Option<std::time::Instant> {
        [self.selections.deadline(), self.dnd.deadline()].into_iter().flatten().min()
    }

    // ----- Drag and drop (step 5) ----------------------------------------

    /// Whether an X11 app's drag is going on.
    pub fn dragging_from_x(&self) -> bool {
        self.dnd.dragging_from_x()
    }

    /// Helix carries an X11 app's drag in the seat's grab: its source.
    pub fn begin_x_drag(&mut self, tx: smithay::reexports::calloop::channel::Sender<DragCmd>) -> XSource {
        self.dnd.begin_from_x(tx)
    }

    /// The X11 app's drag is over an X11 window, or over something else.
    pub fn x_drag_over_x11(&mut self, x11: bool) {
        self.dnd.over_x11(x11);
    }

    /// The seat's drag-and-drop grab ended.
    pub fn drag_grab_ended(&mut self) {
        self.dnd.grab_ended();
    }

    /// What the X11 app's drag source asks.
    pub fn x_drag_cmd(&mut self, cmd: DragCmd) -> Vec<Action> {
        if let Err(err) = self.dnd.cmd(cmd, &mut self.selections) {
            tracing::debug!(%err, "an X11 drag request failed");
        }
        self.absorb();
        Vec::new()
    }

    /// A Wayland drag comes over `win`, at `at` on its surface.
    pub fn drag_enter(&mut self, win: &XWin, source: Arc<dyn smithay::input::dnd::Source>, at: smithay::utils::Point<f64, Logical>) -> Option<XOffer> {
        let offer = self.dnd.enter(win, source, at, &mut self.selections);
        self.absorb();
        offer
    }

    pub fn drag_motion(&mut self, win: &XWin, at: smithay::utils::Point<f64, Logical>, time: u32) {
        self.dnd.motion(win, at, time);
    }

    pub fn drag_leave(&mut self) {
        self.dnd.leave(&mut self.selections);
    }

    pub fn drag_drop(&mut self) {
        self.dnd.drop(&mut self.selections);
    }

    /// One window, for logs and bug reports.
    fn describe_window(&self, id: XId) -> String {
        match self.windows.get(&id) {
            Some(w) => {
                let s = w.state();
                format!("{id:#x} class={:?} title={:?} managed={} override_redirect={} viewable={} surface={}", s.class, s.net_name.as_deref().unwrap_or(&s.wm_name), s.managed, s.override_redirect, s.viewable, s.wl_surface.is_some())
            }
            None => format!("{id:#x} (not a window Helix knows)"),
        }
    }

    /// The window table, one window a line (`RUST_LOG=helix_comp::compositor::xwm=debug`
    /// logs it whenever a window is managed, withdrawn or gone), for bug
    /// reports about X11 apps.
    pub fn describe(&self) -> String {
        let mut ids: Vec<XId> = self.windows.keys().copied().collect();
        ids.sort_unstable();
        ids.into_iter().map(|id| self.describe_window(id)).collect::<Vec<_>>().join("\n")
    }

    fn log_table(&self, why: &str) {
        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::debug!(why, active = %self.describe_window(self.active.load(std::sync::atomic::Ordering::Relaxed)), "X11 windows:\n{}", self.describe());
        }
    }

    /// An X error the server sent: expected for a window that went away
    /// meanwhile (BadWindow, BadDrawable, BadMatch: trace), worth a
    /// warning otherwise, with the window if it is one.
    fn log_x_error(&self, e: &x11rb::x11_utils::X11Error) {
        use x11rb::protocol::ErrorKind as K;
        let vanished = matches!(e.error_kind, K::Window | K::Drawable | K::Match) && !self.windows.contains_key(&e.bad_value);
        if vanished || matches!(e.error_kind, K::Window) {
            tracing::trace!(kind = ?e.error_kind, request = ?e.request_name, bad_value = e.bad_value, "X11 error about a window that went away");
        } else {
            tracing::warn!(kind = ?e.error_kind, request = ?e.request_name, major = e.major_opcode, minor = e.minor_opcode, window = %self.describe_window(e.bad_value), "X11 error");
        }
    }

    /// A request that failed while handling `what`: a window that went
    /// away meanwhile is expected, anything else a warning.
    fn log_failure(&self, err: &ReplyOrIdError, what: &str) {
        match err {
            ReplyOrIdError::X11Error(e) => {
                tracing::debug!(what, "an X11 request failed");
                self.log_x_error(e);
            }
            err => tracing::warn!(%err, what, "the X11 window manager's request failed"),
        }
    }

    pub fn selection_expired(&mut self) -> Vec<Action> {
        let mut actions = Vec::new();
        self.selections.expired(&mut actions);
        self.dnd.expired(&mut self.selections);
        self.absorb();
        actions
    }
}

/// An X event's kind, for logs.
fn event_name(event: &Event) -> &'static str {
    match event {
        Event::CreateNotify(_) => "CreateNotify",
        Event::DestroyNotify(_) => "DestroyNotify",
        Event::MapRequest(_) => "MapRequest",
        Event::MapNotify(_) => "MapNotify",
        Event::UnmapNotify(_) => "UnmapNotify",
        Event::ConfigureRequest(_) => "ConfigureRequest",
        Event::ConfigureNotify(_) => "ConfigureNotify",
        Event::PropertyNotify(_) => "PropertyNotify",
        Event::ClientMessage(_) => "ClientMessage",
        Event::FocusIn(_) => "FocusIn",
        Event::SelectionRequest(_) => "SelectionRequest",
        Event::SelectionNotify(_) => "SelectionNotify",
        Event::XfixesSelectionNotify(_) => "XfixesSelectionNotify",
        Event::SyncAlarmNotify(_) => "SyncAlarmNotify",
        _ => "another X event",
    }
}
