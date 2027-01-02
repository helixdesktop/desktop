//! Helix shell.
//!
//! - [`ShellService`] serves `org.gnome.Shell` (contract:
//!   `helixdesktop/spec/contracts/dbus/org.gnome.Shell.xml` and `.md`).
//! - Requests that need UI (OSD, overview) are published as [`UiEvent`]s for
//!   the shell UI.

use helix_i18n::tr;
use helix_i18n::trf;

pub mod accel;
pub mod agent;
pub mod activation;
pub mod ambient;
pub mod app_grid;
pub mod app_scope;
pub mod app_usage;
pub mod ext_host;
pub mod extensions;
pub mod app_notify;
pub mod auth;
pub mod display_change;
pub mod end_dialog;
pub mod offline_updates;
pub mod extra_keys;
pub mod favorites;
pub mod file_chooser;
pub mod font;
pub mod gsettings;
pub mod geoclue_agent;
pub mod heap;
pub mod housekeeping;
pub mod ibus;
pub mod introspect;
pub mod idle;
pub mod input_sources;
pub mod keyring_prompt;
pub mod kinetic;
pub mod launcher;
pub mod location;
pub mod logind;
pub mod night_light;
pub mod bluetooth_agent;
pub mod bus_signals;
pub mod obex;
pub mod osk_words;
pub mod panel_layout;
pub mod caller;
pub mod calendar;
pub mod click_type;
pub mod clock;
pub mod ical;
pub mod icons;
pub mod icon_cache;
pub mod watchdog;
pub mod workers;
pub mod item_feedback;
pub mod starting;
pub mod markup;
pub mod network_agent;
pub mod vpn_secrets;
pub mod media;
pub mod media_art;
/// The shell's own interface on the accessibility bus (`helix-a11y`).
pub use helix_a11y as a11y;
pub mod a11y_menu;
pub mod dock;
pub mod desktop_icons;
pub mod launcher_entry;
pub mod mount_handler;
pub mod notifications;
pub mod polkit;
pub mod portal_dialog;
pub mod power;
pub mod privacy;
pub mod password_check;
pub mod prompt;
pub mod notify_store;
pub mod recording;
pub mod run_dialog;
pub mod screensaver;
pub mod search;
pub mod secret_exchange;
pub mod secret_service;
/// Event sounds live in `helix-settings`, shared with the compositor.
pub use helix_settings::sound;
pub mod screencast_chooser;
pub mod screenshot;
pub mod screenshot_edit;
pub mod shell_keys;
pub mod shortcuts_inhibit;
pub mod state;
pub mod status;
pub mod text;
pub mod text_edit;
pub mod thumbs;
pub mod ui;
pub mod tray;
pub mod usb_protection;
pub mod user_identity;
pub mod user_switch;
pub mod wallpaper;
pub mod weather;
pub mod wellbeing;
pub mod welcome;
pub mod windows;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use futures_util::StreamExt;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use zbus::fdo::{DBusProxy, RequestNameFlags, RequestNameReply};
use zbus::message::Header;
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{OwnedValue, Value};
use zbus::{connection, interface, Connection};

use crate::state::ShellState;

pub const BUS_NAME: &str = "org.gnome.Shell";
/// The lock screen action mode of `GrabAccelerator`.
pub const ACTION_MODE_LOCK_SCREEN: u32 = 4;
/// `grabFlags`: notify on release as well as press.
pub const GRAB_TRIGGER_RELEASE: u32 = 128;
pub const OBJECT_PATH: &str = "/org/gnome/Shell";
/// Who may grab accelerators, besides Helix's portal backend (for the
/// global shortcuts portal): GNOME's media keys daemon and Settings, as in
/// GNOME.
pub const GRAB_CALLERS: &[&str] = &["org.gnome.SettingsDaemon.MediaKeys", "org.gnome.Settings"];

/// Who may show the shell's own UI (`ShowOSD`, `ShowMonitorLabels`,
/// `HideMonitorLabels`, `ScreenTransition`): GNOME's media keys daemon and
/// Settings, as in GNOME, and Helix's compositor (it owns
/// `org.gnome.Mutter.DisplayConfig`; the display-mode OSD).
pub const UI_CALLERS: &[&str] = &["org.gnome.SettingsDaemon.MediaKeys", "org.gnome.Settings", "org.gnome.Mutter.DisplayConfig"];

/// Refuse callers that may not grab accelerators.
async fn check_grabber(conn: &Connection, header: &Header<'_>) -> zbus::fdo::Result<()> {
    let portal = caller::portal_name();
    let names: Vec<&str> = GRAB_CALLERS.iter().copied().chain([portal.as_str()]).collect();
    caller::require_owner(conn, header, &names).await
}
/// The GNOME version whose surface Helix implements (see
/// helixdesktop/spec `gnome-compatibility.md`).
pub const SHELL_VERSION: &str = "51.0";

/// An on-screen display request.
#[derive(Debug, Clone, PartialEq)]
pub struct Osd {
    pub icon: Option<String>,
    pub label: Option<String>,
    pub level: Option<f64>,
    pub max_level: f64,
    pub connector: Option<String>,
}

impl Osd {
    fn from_params(params: &HashMap<String, OwnedValue>) -> Self {
        let string = |k: &str| match params.get(k).map(|v| &**v) {
            Some(Value::Str(s)) => Some(s.to_string()),
            _ => None,
        };
        let double = |k: &str| match params.get(k).map(|v| &**v) {
            Some(Value::F64(d)) => Some(*d),
            _ => None,
        };
        Self {
            icon: string("icon"),
            // Helix's compositor sends its labels in English, marked for
            // translation; other senders' labels are not in the catalogue
            // and stay as they are.
            label: string("label").map(|l| helix_i18n::tr_dyn(&l)),
            level: double("level"),
            max_level: double("max_level").unwrap_or(1.0),
            connector: string("connector"),
        }
    }
}

/// Requests for the shell UI.
#[derive(Debug, Clone, PartialEq)]
pub enum UiEvent {
    Overview(bool),
    /// `org.gnome.desktop.interface` `icon-theme` changed.
    IconTheme,
    /// The accessibility switches changed (or were read at start).
    A11y(a11y_menu::Status),
    /// The panel layout keys (`org.helixdesktop.shell`).
    PanelLayout(panel_layout::Keys),
    /// Apps' status icons, in the order they registered.
    Tray(Vec<tray::Item>),
    /// What extensions show (panel items, toggles, sliders).
    Extensions(ext_host::Snapshot),
    /// The extensions, for the Extensions dialog.
    ExtensionList(Vec<ext_host::Info>),
    /// Ask the user to approve an extension's permissions.
    ApproveExtension(ext_host::approval::ApprovalSlot),
    /// Show an extension item's menu below it, at `x`.
    ExtMenu { full_id: String, menu: String, x: i32, entries: Vec<ext_host::MenuEntry> },
    /// Show status icon `key`'s menu below it, at `x`.
    TrayMenu { key: String, x: i32, entries: Vec<tray::MenuEntry> },
    /// Whether the dwell click type window should show.
    ClickTypeWindow(bool),
    /// The compositor's dwell click type.
    ClickType(String),
    /// The dock's settings changed (or were read at start).
    Dock(dock::DockSettings),
    /// An app's launcher entry (count, progress, urgency); `None` when it
    /// went away.
    LauncherEntry(String, Option<launcher_entry::Entry>),
    /// Mounted drives (for the dock).
    Mounts(Vec<media::MountInfo>),
    /// The desktop icons to show (`None`: none).
    DesktopIcons(Option<Vec<desktop_icons::DesktopItem>>),
    /// Whether the trash holds anything.
    Trash(bool),
    Osd(Osd),
    MonitorLabels(HashMap<String, i32>),
    HideMonitorLabels,
    /// Ask the compositor to deliver this accelerator for `action` (also
    /// while locked, with `when_locked`).
    Bind { action: u32, accelerator: accel::Accelerator, when_locked: bool },
    Unbind { action: u32 },
    /// Lock the session now.
    Lock,
    /// Show the application launcher (`ShowApplications`, `FocusSearch`).
    Launcher,
    /// The notification banner to show, or none.
    Banner(Option<notifications::Banner>),
    /// The notification list changed.
    Notifications(notifications::List),
    /// The message tray's calendar data.
    Calendar(Box<calendar::CalendarData>),
    /// The media player for the lock screen.
    LockMedia(Option<calendar::Player>),
    /// A media player seeked or changed: the chosen player read again,
    /// for the media cards that are open.
    MediaPlayer(Option<calendar::Player>),
    /// Who the lock screen shows: real name and picture.
    LockIdentity(Box<user_identity::Identity>),
    /// Album art read for the lock screen (its URL), if it could be.
    LockArt(String, Option<helix_draw::Image>),
    /// Show (or update, or with `None` hide) the break screen.
    Break(Option<wellbeing::BreakView>),
    /// `org.gnome.desktop.notifications show-banners` changed.
    DoNotDisturb(bool),
    /// Whether the app grid shows its "Recent" row (`org.helixdesktop.shell
    /// app-grid-recent` and `remember-app-usage`; read at start and
    /// whenever either changes).
    RecentApps(bool),
    /// The end-session confirmation dialog to show, or none.
    EndDialog(Option<end_dialog::EndDialog>),
    /// Which power actions the Power menu may offer.
    PowerAvailability(logind::Availability),
    /// Activate window `id` (a "<window> is ready" notification).
    ActivateWindow(u32),
    /// App folders changed (renamed from the app grid).
    FoldersChanged,
    /// Apps holding up logout (name, reason), for the lock screen's
    /// Restart / Power Off question.
    LockBlockers(Vec<(String, String)>),
    /// Whether a display manager can switch users (`user_switch`).
    UserSwitch(bool),
    /// Ask whether to keep a display change (countdown seconds), or stop
    /// asking.
    DisplayChange(Option<u32>),
    /// Screenshot work for the UI (capture, picking, flash).
    Screenshot(screenshot::JobSlot),
    /// Ask which monitor to share with an app.
    ShareScreen(screencast_chooser::QuestionSlot),
    /// Ask whether an app may control input (remote desktop).
    AllowControl(screencast_chooser::ControlSlot),
    /// The open windows (for remembered screen casts).
    Windows(screencast_chooser::WindowsSlot),
    /// Whether the screen is being shared (panel indicator).
    Sharing(bool),
    /// Whether the screen is being recorded (panel indicator).
    Recording(bool),
    /// Key settings changed: bind the shell's keys again.
    RebindKeys,
    /// Ask for a password (or update the prompt shown).
    Prompt(prompt::PromptSlot),
    /// Close the prompt dialog.
    PromptDone,
    /// Replace the rows of the prompt shown (its selection follows the
    /// selected row's text); no rows cancel it.
    PromptRows(Vec<String>),
    /// A file's preview for the file chooser (`None`: it cannot be
    /// shown).
    FilePreview(String, Option<Preview>),
    /// Show the file chooser (`org.helixdesktop.PortalDialog.ChooseFiles`).
    ChooseFiles(file_chooser::RequestSlot),
    /// What the file chooser asked to list (`serial` of the request), or
    /// why it cannot be: a folder comes in batches as it is read, `done`
    /// with the last.
    FilesListed { serial: u64, entries: Result<Vec<helix_settings::files::Entry>, String>, done: bool },
    /// A file's thumbnail for the file chooser's grid, made `px` big
    /// (`None`: it has none).
    FileThumb { path: String, px: u32, image: Option<helix_draw::Image> },
    /// A volume the file chooser asked to mount was mounted, or why not.
    FilesMounted { root: String, result: Result<(), String> },
    /// The file chooser's places, read again.
    FilesPlaces(Vec<helix_settings::files::Place>),
    /// A folder the file chooser asked for was made (or why not).
    FolderMade { serial: u64, result: Result<std::path::PathBuf, String> },
    /// A search provider answered: its results for search `serial`.
    SearchResults { serial: u64, provider: usize, hits: Vec<launcher::SearchHit> },
    /// `org.gnome.desktop.a11y.interface` `high-contrast`.
    HighContrast(bool),
    /// `org.gnome.desktop.interface` `text-scaling-factor`.
    TextScale(f64),
    /// `org.gnome.desktop.interface` `accent-color`.
    Accent(helix_draw::accent::Accent),
    /// The family of `org.gnome.desktop.interface` `font-name` (`None`:
    /// the system font).
    InterfaceFont(Option<String>),
    /// `show-status-shapes` and `keyboard-focus-visible-timeout`.
    InterfaceA11y { shapes: bool, focus_timeout: i32 },
    /// System status (panel icons, quick settings switches).
    Status(Box<status::Status>),
    /// The desktop and lock screen backgrounds to show.
    Background { desktop: Box<wallpaper::Background>, lock: Box<wallpaper::Background> },
    /// From IBus, for the input method.
    Ime(ibus::ImEvent),
    /// Quick settings values: volume (percent, muted, max) and brightness
    /// (percent), each when available.
    QuickSettings { volume: Option<(u32, bool, u32)>, brightness: Option<u32> },
    /// The remembered answer for a window asking for all shortcuts.
    ShortcutsAnswer { id: u32, allowed: bool },
    /// Ask whether a window may have all shortcuts (no answer stored).
    AskShortcuts { id: u32, app_id: String },
    /// Ask the user about an agent: consent or a sensitive action
    /// (helixdesktop/desktop#143).
    AgentPrompt(agent::prompt::RequestSlot),
    /// The agents the top bar's indicator lists (none: no indicator).
    AgentsActive(Vec<agent::prompt::Active>),
    /// What agents may read of the windows, workspaces and monitors
    /// (helixdesktop/desktop#146).
    AgentSnapshot(agent::desktop::SnapshotSlot),
    /// Window and workspace requests of agents, for the compositor's
    /// window list (helixdesktop/desktop#147).
    AgentWindow(agent::actions::WindowSlot),
    /// Agents' clipboard reads and copies, through the compositor
    /// (helixdesktop/desktop#151).
    AgentClipboard(agent::clipboard::ClipboardSlot),
    /// Agents' screenshots and input, through the compositor
    /// (helixdesktop/desktop#150).
    AgentScreen(agent::screen::ScreenSlot),
    /// An agent's question for the user (helixdesktop/desktop#148).
    AgentQuestion(agent::talk::QuestionSlot),
    /// Close an agent's question (by its id) unanswered: its time ran
    /// out, its agent lost access, or it was answered.
    AgentQuestionClose(u64),
}

/// What the quick settings menu changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuickChange {
    /// Nothing: just read the values.
    Refresh,
    Volume(u32),
    Mute,
    Brightness(u32),
    /// Wi-Fi, Bluetooth, airplane mode or the power profile.
    Toggle(status::Toggle),
}

/// Power menu entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerAction {
    Lock,
    Suspend,
    LogOut,
    /// "Switch User…": lock, then the display manager's login screen.
    SwitchUser,
    Restart,
    PowerOff,
}

/// Reports from the shell UI back to the D-Bus side.
#[derive(Debug, Clone, PartialEq)]
pub enum UiRequest {
    /// A click, scroll or menu choice on a status icon.
    Tray(tray::Request),
    /// Something done to an extension's item (`<extension id>/<item id>`).
    ExtAction(String, ext_host::Action),
    /// The Extensions dialog: turn one on (approving its permissions) or
    /// off, or change a setting.
    ExtEnable(String, bool),
    ExtSetting(String, String, ext_host::manifest::SettingValue),
    /// Quick settings opened (extensions waiting to be seen start).
    QuickSettingsOpened,
    /// (1.1) Run an extension command.
    ExtCommand(String),
    /// Decode a file's preview for the file chooser.
    Preview(String),
    /// List a folder, the recent files or a search for the file chooser,
    /// off the UI thread; the answer comes back as `FilesListed`.
    ListFiles { serial: u64, listing: file_chooser::Listing },
    /// Read the file chooser's places again (`FilesPlaces`), with Recent
    /// when `recent` and the Trash when `trash`.
    FilesPlaces { recent: bool, trash: bool },
    /// The thumbnails the file chooser's grid wants now (most wanted
    /// first), `px` big: they replace those asked before and not started
    /// (`FileThumb`).
    Thumbnails { px: u32, paths: Vec<String> },
    /// Make a new folder for the file chooser (`FolderMade`).
    MakeFolder { serial: u64, path: std::path::PathBuf },
    /// The UI opened/closed the launcher itself.
    Overview(bool),
    /// The dock's "Empty Trash": ask, then empty it.
    EmptyTrash,
    /// An entry of an app's quicklist was chosen.
    QuickItem(launcher_entry::Quicklist, i32),
    /// The dwell click type was chosen in its window.
    SetClickType(String),
    /// A bound accelerator was pressed or released.
    Accelerator { action: u32, pressed: bool, time: u32 },
    /// The compositor refused (or cannot offer) the binding.
    GrabFailed { action: u32 },
    /// The lock is in place.
    Locked,
    /// The user unlocked.
    Unlocked,
    /// The lock was refused or taken away.
    LockGone,
    /// A banner was clicked (`action` None) or one of its buttons pressed.
    NotificationActivated { id: u32, action: Option<String> },
    /// A banner's (or list entry's) close button was pressed.
    NotificationDismissed { id: u32 },
    /// The pointer is over banner `id`, or keyboard focus is in it (or no
    /// longer): its timer waits meanwhile.
    BannerHeld { id: u32, held: bool },
    /// The notification list was opened.
    NotificationListOpened,
    /// "Clear" in the notification list.
    NotificationsCleared,
    /// The Do Not Disturb switch was flipped (true = on).
    SetDoNotDisturb(bool),
    /// A link in a notification was clicked.
    OpenUri(String),
    /// The break screen's buttons.
    BreakAnswer(wellbeing::Answer),
    /// The lock screen wants the player (after pressing a button).
    LockMedia(Option<shell_keys::Playback>),
    /// Window `id` (titled, of app) wants attention, or no longer does.
    WindowAttention { id: u32, wanting: bool, title: String, app_id: String },
    /// The apps with windows (app id → 1 running, 2 focused).
    RunningApps(HashMap<String, u32>),
    /// A window opened, closed, was renamed or took the focus
    /// (`org.gnome.Shell.Introspect.WindowsChanged`).
    WindowsChanged,
    /// The tray's calendar shows `[from, to)`: read its data.
    Calendar { from: i64, to: i64 },
    /// A media button in the tray; then read the calendar data again.
    Media { command: shell_keys::Playback, from: i64, to: i64 },
    /// The user answered the end-session dialog.
    /// The answer, and the updates check box.
    EndDialogAnswer(end_dialog::Choice, Option<bool>),
    /// A power menu entry was chosen.
    Power(PowerAction),
    /// `panel-run-dialog`: ask for a command to run.
    RunDialog,
    /// Ask for a new name for app folder `id`.
    RenameFolder { id: String, name: String },
    /// Restart or Power Off confirmed on the lock screen.
    LockPower(PowerAction),
    /// The lock screen asks which apps hold up logout.
    LockBlockers,
    /// The lock screen asks who the user is (AccountsService), for login
    /// name `.0`.
    LockIdentity(String),
    /// The lock screen wants the album art at this URL.
    LockArt(String),
    /// The user kept or reverted a display change (or time ran out).
    DisplayChangeAnswer { keep: bool },
    /// A screenshot, brightness or volume key was pressed.
    ShellKey(shell_keys::KeyAction),
    /// For IBus, from the input method.
    Ime(ibus::ImRequest),
    /// Quick settings: change something (or nothing), then report.
    QuickSettings(QuickChange),
    /// Window `id` of app `app_id` asks for all keyboard shortcuts: look
    /// up the remembered answer.
    ShortcutsInhibit { id: u32, app_id: String },
    /// Remember the user's answer for `app_id`.
    StoreShortcutsAnswer { app_id: String, allowed: bool },
    /// The panel's "Recording" indicator was clicked.
    StopRecording,
    /// *Stop* in the agent indicator's menu: end that agent's session
    /// grant (by agent id).
    StopAgent(String),
    /// *Restore now* in the agent indicator's menu: put that temporary
    /// change back now (by change id).
    RestoreChange(String),
    /// Ask the search providers (`query` empty: the launcher opened).
    Search { serial: u64, query: String },
    /// A search provider's result was chosen.
    SearchActivate { provider: usize, id: String, query: String },
    /// Open the provider's app with the search.
    SearchLaunch { provider: usize, query: String },
}

/// The exported `org.gnome.Shell` object.
pub struct Shell {
    state: Arc<Mutex<ShellState>>,
    ui: mpsc::UnboundedSender<UiEvent>,
    /// Whether the session is locked (the lock screen action mode).
    lock: screensaver::SharedStatus,
}

impl Shell {
    fn state(&self) -> MutexGuard<'_, ShellState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn bind_in_compositor(&self, action: u32) {
        if action == 0 {
            return;
        }
        let grab = self.state().grab_for(action).map(|g| (g.accelerator.clone(), g.mode_flags));
        if let Some((accelerator, mode_flags)) = grab {
            let when_locked = mode_flags & ACTION_MODE_LOCK_SCREEN != 0;
            let _ = self.ui.send(UiEvent::Bind { action, accelerator, when_locked });
        }
    }

    /// Emit AcceleratorActivated/Deactivated if the grab applies in the
    /// current action mode.
    pub async fn accelerator_event(
        &self,
        action: u32,
        pressed: bool,
        time: u32,
        emitter: &SignalEmitter<'_>,
    ) -> zbus::Result<()> {
        let locked = screensaver::status(&self.lock).locked();
        let (applies, mode, on_release) = {
            let state = self.state();
            let mode = if locked { ACTION_MODE_LOCK_SCREEN } else { state.action_mode() };
            let grab = state.grab_for(action);
            let applies = grab.is_some_and(|g| g.mode_flags & mode != 0);
            let on_release = grab.is_some_and(|g| g.grab_flags & GRAB_TRIGGER_RELEASE != 0);
            (applies, mode, on_release)
        };
        // Releases only for grabs that ask for them.
        if !applies || (!pressed && !on_release) {
            return Ok(());
        }
        let params = HashMap::from([
            ("device-id", Value::from(0u32)),
            ("timestamp", Value::from(time)),
            ("action-mode", Value::from(mode)),
            ("device-node", Value::from("")),
        ]);
        tracing::debug!(action, pressed, "accelerator");
        if pressed {
            Self::accelerator_activated(emitter, action, params).await
        } else {
            Self::accelerator_deactivated(emitter, action, params).await
        }
    }

    /// The compositor could not bind the accelerator; forget the grab.
    pub fn grab_failed(&self, action: u32) {
        if self.state().ungrab(action) {
            tracing::warn!(action, "accelerator could not be bound by the compositor; grab dropped");
        }
    }

    /// Overview state changed by the shell UI itself (no echo to the UI).
    pub async fn set_overview_from_ui(&self, active: bool, emitter: &SignalEmitter<'_>) -> zbus::Result<()> {
        if self.state().set_overview_active(active) {
            self.overview_active_changed(emitter).await?;
        }
        Ok(())
    }

    /// Show the launcher (part of the overview state, `OverviewActive`).
    async fn show_overview(&self, emitter: &SignalEmitter<'_>) -> zbus::Result<()> {
        let _ = self.ui.send(UiEvent::Launcher);
        if self.state().set_overview_active(true) {
            self.overview_active_changed(emitter).await?;
        }
        Ok(())
    }
}

fn sender(header: &Header<'_>) -> Option<String> {
    header.sender().map(|s| s.to_string())
}

#[interface(name = "org.gnome.Shell")]
impl Shell {
    async fn eval(&self, _script: &str) -> (bool, String) {
        // Eval is only available in unsafe mode, which Helix does not have.
        (false, String::new())
    }

    async fn focus_search(&self, #[zbus(signal_emitter)] e: SignalEmitter<'_>, #[zbus(header)] header: Header<'_>, #[zbus(connection)] conn: &Connection) -> zbus::fdo::Result<()> {
        caller::require_unsandboxed(conn, &header).await?;
        Ok(self.show_overview(&e).await?)
    }

    #[zbus(name = "ShowOSD")]
    async fn show_osd(&self, params: HashMap<String, OwnedValue>, #[zbus(header)] header: Header<'_>, #[zbus(connection)] conn: &Connection) -> zbus::fdo::Result<()> {
        caller::require_owner(conn, &header, UI_CALLERS).await?;
        let osd = Osd::from_params(&params);
        tracing::info!(?osd, "OSD");
        let _ = self.ui.send(UiEvent::Osd(osd));
        Ok(())
    }

    async fn show_monitor_labels(&self, params: HashMap<String, OwnedValue>, #[zbus(header)] header: Header<'_>, #[zbus(connection)] conn: &Connection) -> zbus::fdo::Result<()> {
        caller::require_owner(conn, &header, UI_CALLERS).await?;
        let labels = params
            .iter()
            .filter_map(|(connector, v)| match &**v {
                Value::I32(n) => Some((connector.clone(), *n)),
                Value::Value(inner) => match **inner {
                    Value::I32(n) => Some((connector.clone(), n)),
                    _ => None,
                },
                _ => None,
            })
            .collect();
        let _ = self.ui.send(UiEvent::MonitorLabels(labels));
        Ok(())
    }

    async fn hide_monitor_labels(&self, #[zbus(header)] header: Header<'_>, #[zbus(connection)] conn: &Connection) -> zbus::fdo::Result<()> {
        caller::require_owner(conn, &header, UI_CALLERS).await?;
        let _ = self.ui.send(UiEvent::HideMonitorLabels);
        Ok(())
    }

    async fn focus_app(&self, id: &str, #[zbus(signal_emitter)] e: SignalEmitter<'_>, #[zbus(header)] header: Header<'_>, #[zbus(connection)] conn: &Connection) -> zbus::fdo::Result<()> {
        caller::require_unsandboxed(conn, &header).await?;
        tracing::info!(id, "FocusApp");
        Ok(self.show_overview(&e).await?)
    }

    async fn show_applications(&self, #[zbus(signal_emitter)] e: SignalEmitter<'_>, #[zbus(header)] header: Header<'_>, #[zbus(connection)] conn: &Connection) -> zbus::fdo::Result<()> {
        caller::require_unsandboxed(conn, &header).await?;
        Ok(self.show_overview(&e).await?)
    }

    async fn grab_accelerator(
        &self,
        accelerator: &str,
        mode_flags: u32,
        grab_flags: u32,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] conn: &Connection,
    ) -> zbus::fdo::Result<u32> {
        check_grabber(conn, &header).await?;
        let action = self
            .state()
            .grab(accelerator, mode_flags, grab_flags, sender(&header).as_deref());
        tracing::info!(accelerator, action, "GrabAccelerator");
        self.bind_in_compositor(action);
        Ok(action)
    }

    async fn grab_accelerators(
        &self,
        accelerators: Vec<(String, u32, u32)>,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] conn: &Connection,
    ) -> zbus::fdo::Result<Vec<u32>> {
        check_grabber(conn, &header).await?;
        let owner = sender(&header);
        let actions: Vec<u32> = {
            let mut state = self.state();
            accelerators
                .iter()
                .map(|(accel, modes, flags)| state.grab(accel, *modes, *flags, owner.as_deref()))
                .collect()
        };
        for action in &actions {
            self.bind_in_compositor(*action);
        }
        Ok(actions)
    }

    /// False if `action` was not grabbed by the caller.
    async fn ungrab_accelerator(
        &self,
        action: u32,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] conn: &Connection,
    ) -> zbus::fdo::Result<bool> {
        check_grabber(conn, &header).await?;
        let found = self.state().ungrab_owned(action, sender(&header).as_deref());
        if found {
            let _ = self.ui.send(UiEvent::Unbind { action });
        }
        Ok(found)
    }

    /// Releases every listed grab of the caller; false if any of them was
    /// not grabbed (by the caller).
    async fn ungrab_accelerators(
        &self,
        actions: Vec<u32>,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] conn: &Connection,
    ) -> zbus::fdo::Result<bool> {
        check_grabber(conn, &header).await?;
        let owner = sender(&header);
        let mut state = self.state();
        let mut all_found = true;
        for action in actions {
            // No short-circuit: release the rest even after a miss.
            let found = state.ungrab_owned(action, owner.as_deref());
            if found {
                let _ = self.ui.send(UiEvent::Unbind { action });
            }
            all_found &= found;
        }
        Ok(all_found)
    }

    async fn screen_transition(&self, #[zbus(header)] header: Header<'_>, #[zbus(connection)] conn: &Connection) -> zbus::fdo::Result<()> {
        caller::require_owner(conn, &header, UI_CALLERS).await?;
        // No transition effect yet.
        Ok(())
    }

    #[zbus(property)]
    async fn mode(&self) -> String {
        "user".to_owned()
    }

    #[zbus(property)]
    async fn overview_active(&self) -> bool {
        self.state().overview_active()
    }

    #[zbus(property)]
    async fn set_overview_active(&self, active: bool, #[zbus(header)] header: Option<Header<'_>>, #[zbus(connection)] conn: &Connection) -> zbus::fdo::Result<()> {
        // No header: set from within the shell.
        if let Some(header) = &header {
            caller::require_unsandboxed(conn, header).await?;
        }
        if self.state().set_overview_active(active) {
            let _ = self.ui.send(UiEvent::Overview(active));
        }
        Ok(())
    }

    #[zbus(property)]
    async fn shell_version(&self) -> String {
        SHELL_VERSION.to_owned()
    }

    #[zbus(signal)]
    pub async fn accelerator_activated(
        emitter: &SignalEmitter<'_>,
        action: u32,
        parameters: HashMap<&str, Value<'_>>,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    pub async fn accelerator_deactivated(
        emitter: &SignalEmitter<'_>,
        action: u32,
        parameters: HashMap<&str, Value<'_>>,
    ) -> zbus::Result<()>;
}

/// The running `org.gnome.Shell` service.
pub struct ShellService {
    conn: Connection,
    /// Owns the names sandboxed apps may talk to (see [`ShellService::start`]).
    public: Connection,
    state: Arc<Mutex<ShellState>>,
    watcher: JoinHandle<()>,
    auth: Arc<dyn auth::Authenticator>,
    center: notifications::Center,
    ticker: JoinHandle<()>,
    ui: mpsc::UnboundedSender<UiEvent>,
    night_light: night_light::Handle,
    ibus: Arc<tokio::sync::Mutex<ibus::Ibus>>,
    recorder: recording::Recorder,
    tray: tray::Tray,
    extensions: ext_host::ExtHost,
    agent: agent::AgentAccess,
}

impl ShellService {
    /// Serve `org.gnome.Shell`; UI requests arrive on the returned receiver.
    ///
    /// `public` (to the same bus) is a second connection for the names
    /// sandboxed apps are commonly allowed to talk to: notifications, the
    /// screen saver and the status icon watcher. A sandbox's D-Bus proxy
    /// lets it call anything on a connection that owns a name it may talk
    /// to, so the shell's private interfaces stay off that connection.
    pub async fn start(
        builder: connection::Builder<'_>,
        public: connection::Builder<'_>,
    ) -> zbus::Result<(Self, mpsc::UnboundedReceiver<UiEvent>)> {
        let state = Arc::new(Mutex::new(ShellState::new()));
        let (ui, ui_rx) = mpsc::unbounded_channel();
        let ui_for_watcher = ui.clone();
        let auth = auth::authenticator();
        let lock_status: screensaver::SharedStatus = Default::default();
        let saver = screensaver::ScreenSaver {
            status: lock_status.clone(),
            ui: ui.clone(),
            auth: auth.clone(),
        };
        let center = notifications::Center::new(ui.clone(), lock_status.clone());
        let night_light = night_light::Handle::default();
        let recorder = recording::Recorder::new(ui.clone(), Some(center.clone()));
        let prompter = keyring_prompt::Prompter::new(ui.clone());
        let status_icons = tray::Tray::new(ui.clone());
        let extensions = ext_host::ExtHost::new(ui.clone());
        let agent_access = agent::AgentAccess::new(
            lock_status.clone(),
            agent::Setup { consent: agent::prompt::consent(ui.clone()), confirm: agent::prompt::confirm(ui.clone()), ..agent::Setup::default() },
        );
        agent_access.set_indicator(ui.clone());
        agent_access.set_desktop(agent::Desktop { ui: ui.clone(), notifications: Some(center.clone()) });
        // The shell's own lookups of the screen saver use this copy; the
        // name's owner serves the other (they share their state).
        let public_saver = screensaver::ScreenSaver { status: saver.status.clone(), ui: saver.ui.clone(), auth: saver.auth.clone() };
        let public = public
            .serve_at(screensaver::OBJECT_PATH, public_saver)?
            .serve_at(notifications::FDO_PATH, notifications::FdoNotifications { center: center.clone() })?
            .serve_at(notifications::GTK_PATH, notifications::GtkNotifications { center: center.clone() })?
            .serve_at(tray::OBJECT_PATH, tray::Watcher { tray: status_icons.clone() })?
            .build()
            .await?;
        agent_access.set_public(&public);
        let introspection = introspect::Introspect::default();
        let conn = builder
            .serve_at(OBJECT_PATH, Shell { state: state.clone(), ui: ui.clone(), lock: lock_status.clone() })?
            .serve_at(OBJECT_PATH, extensions::Extensions)?
            .serve_at(screensaver::OBJECT_PATH, saver)?
            .serve_at(
                end_dialog::OBJECT_PATH,
                end_dialog::EndSessionDialog { ui: ui.clone(), open_kind: Default::default(), update_triggered: Default::default() },
            )?
            .serve_at(
                screenshot::OBJECT_PATH,
                screenshot::Screenshot { screens: screenshot::Screens::with_notifications(ui.clone(), center.clone()) },
            )?
            .serve_at(
                screenshot::OBJECT_PATH,
                screenshot::WindowPicker { screens: screenshot::Screens::new(ui.clone()) },
            )?
            .serve_at(screenshot::OBJECT_PATH, screenshot::WindowPick { screens: screenshot::Screens::new(ui.clone()) })?
            .serve_at(introspect::OBJECT_PATH, introspection.clone())?
            .serve_at(
                screenshot::OBJECT_PATH,
                screenshot::HelixScreenshot { screens: screenshot::Screens::with_notifications(ui.clone(), center.clone()) },
            )?
            .serve_at(recording::OBJECT_PATH, recording::Screencast { recorder: recorder.clone() })?
            .serve_at(keyring_prompt::OBJECT_PATH, prompter.clone())?
            .serve_at(ext_host::manager::OBJECT_PATH, ext_host::manager::Manager { host: extensions.clone() })?
            .serve_at(night_light::OBJECT_PATH, night_light::ColorService { handle: night_light.clone() })?
            .serve_at(
                screencast_chooser::OBJECT_PATH,
                screencast_chooser::ScreenCastChooser { ui: ui.clone(), busy: Default::default() },
            )?
            .serve_at(
                display_change::OBJECT_PATH,
                display_change::DisplayChangeDialog { ui: ui.clone(), open: Default::default() },
            )?
            .serve_at(agent::OBJECT_PATH, agent::Agent1 { access: agent_access.clone() })?
            .serve_at(agent::OBJECT_PATH, agent::AgentAccessSettings { access: agent_access.clone() })?
            .build()
            .await?;
        let _ = introspection.conn.set(conn.clone());
        // Temporary changes a shell that did not stop normally left
        // pending: put back before the desktop shows.
        agent_access.restore_leftovers().await;
        agent_access.attach(&conn);
        match conn
            .request_name_with_flags(BUS_NAME, RequestNameFlags::DoNotQueue.into())
            .await?
        {
            RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner => {}
            _ => return Err(zbus::Error::NameTaken),
        }
        tracing::info!(name = BUS_NAME, "shell ready");
        match public
            .request_name_with_flags(screensaver::BUS_NAME, RequestNameFlags::DoNotQueue.into())
            .await
        {
            Ok(RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner) => {
                if let Err(err) = auth.available() {
                    tracing::warn!(%err, "screen locking unavailable");
                }
            }
            other => tracing::warn!(?other, "cannot own org.gnome.ScreenSaver; screen locking unavailable"),
        }
        for (conn, name) in [
            (&public, notifications::FDO_BUS_NAME),
            (&public, notifications::GTK_BUS_NAME),
            (&public, tray::BUS_NAME),
            (&conn, night_light::BUS_NAME),
            (&conn, recording::BUS_NAME),
            (&conn, introspect::BUS_NAME),
        ] {
            match conn.request_name_with_flags(name, RequestNameFlags::DoNotQueue.into()).await {
                Ok(RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner) => {}
                other => tracing::warn!(name, ?other, "cannot own service name"),
            }
        }
        // gcr's prompter: taken over from a running gcr prompter.
        match conn
            .request_name_with_flags(keyring_prompt::BUS_NAME, RequestNameFlags::ReplaceExisting | RequestNameFlags::DoNotQueue)
            .await
        {
            Ok(RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner) => prompter.follow_clients(conn.clone()),
            other => tracing::warn!(?other, "cannot own the keyring prompter name; keyring prompts use gcr's own dialog"),
        }
        let ticker = notifications::spawn_ticker(center.clone(), public.clone());

        let mut changes = DBusProxy::new(&conn).await?.receive_name_owner_changed().await?;
        let watched = state.clone();
        let watcher_ui = ui_for_watcher;
        let watcher = tokio::spawn(async move {
            while let Some(signal) = changes.next().await {
                let Ok(args) = signal.args() else { continue };
                let name = args.name().as_str();
                if name.starts_with(':') && args.new_owner().is_none() {
                    let removed = watched
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove_owner(name);
                    if !removed.is_empty() {
                        tracing::debug!(name, ?removed, "released accelerators of departed client");
                    }
                    for action in removed {
                        let _ = watcher_ui.send(UiEvent::Unbind { action });
                    }
                }
            }
        });
        let ibus = Arc::new(tokio::sync::Mutex::new(ibus::Ibus::new(ui.clone())));
        Ok((Self { conn, public, state, watcher, auth, center, ticker, ui, night_light, ibus, recorder, tray: status_icons, extensions, agent: agent_access }, ui_rx))
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// Agent Access (grants and the policy check).
    pub fn agent_access(&self) -> &agent::AgentAccess {
        &self.agent
    }

    /// The connection owning notifications, the screen saver and the
    /// status icon watcher.
    pub fn public_connection(&self) -> &Connection {
        &self.public
    }

    /// The password checker the lock screen uses.
    pub fn authenticator(&self) -> Arc<dyn auth::Authenticator> {
        self.auth.clone()
    }

    /// Lock now (e.g. the compositor restarted us while locked).
    pub async fn lock(&self) -> zbus::Result<()> {
        lock_via(&self.conn).await
    }

    /// Accelerators currently grabbed, as (action, normalized accelerator).
    pub fn grabbed(&self) -> Vec<(u32, String)> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .grabs()
            .map(|(id, g)| (*id, g.accelerator.to_string()))
            .collect()
    }

    /// Night Light's state, shared with `org.gnome.SettingsDaemon.Color`.
    pub fn night_light(&self) -> night_light::Handle {
        self.night_light.clone()
    }

    /// Where UI events go (for tasks that report to the UI).
    pub fn ui_sender(&self) -> mpsc::UnboundedSender<UiEvent> {
        self.ui.clone()
    }

    /// Lets the UI report back (overview changes, key presses).
    pub fn ui_bridge(&self) -> UiBridge {
        UiBridge {
            conn: self.conn.clone(),
            public: self.public.clone(),
            center: self.center.clone(),
            ui: self.ui.clone(),
            ibus: self.ibus.clone(),
            recorder: self.recorder.clone(),
            tray: self.tray.clone(),
            extensions: self.extensions.clone(),
            agent: self.agent.clone(),
            search: search::Searcher::default(),
            attention_notices: Default::default(),
        }
    }

    /// Run the extensions for the rest of the session.
    pub fn run_extensions(&self) -> impl std::future::Future<Output = ()> + Send + 'static {
        self.extensions.clone().run(self.conn.clone(), self.center.clone())
    }

    /// Stop the extensions' processes (the session ends).
    pub fn stop_extensions(&self) {
        self.extensions.stop_all();
    }

    /// The notification center (e.g. to follow settings).
    pub fn notifications(&self) -> notifications::Center {
        self.center.clone()
    }

    pub async fn shutdown(self) -> zbus::Result<()> {
        // Agents' temporary changes go back first (README.md, "Changes,
        // undo and restoring": the session that asked for them ends).
        self.agent.session_ending().await;
        self.ticker.abort();
        self.watcher.abort();
        self.conn.release_name(BUS_NAME).await?;
        Ok(())
    }
}

/// See [`ShellService::ui_bridge`].
#[derive(Clone)]
pub struct UiBridge {
    conn: Connection,
    public: Connection,
    center: notifications::Center,
    ui: mpsc::UnboundedSender<UiEvent>,
    ibus: Arc<tokio::sync::Mutex<ibus::Ibus>>,
    recorder: recording::Recorder,
    tray: tray::Tray,
    extensions: ext_host::ExtHost,
    agent: agent::AgentAccess,
    search: search::Searcher,
    /// "<window> is ready" notifications, by window id.
    attention_notices: Arc<std::sync::Mutex<std::collections::HashMap<u32, u32>>>,
}

/// A file chooser preview: a picture (the file, or its thumbnail), or a
/// text file's first lines.
#[derive(Debug, Clone, PartialEq)]
pub enum Preview {
    Image(std::sync::Arc<helix_draw::Image>),
    Text(Vec<String>),
}

/// Largest file previewed.
const PREVIEW_MAX_BYTES: u64 = 32 << 20;

/// A file's preview (pictures at most 480 × 480), if it can be shown: a
/// picture as it is, text as its first lines, anything else by its
/// thumbnail (`helix_settings::thumbnails`).
fn preview_image(path: &str) -> Option<Preview> {
    use helix_settings::thumbnails;
    let path = std::path::Path::new(path);
    if std::fs::metadata(path).ok()?.len() > PREVIEW_MAX_BYTES && !thumbnails::thumbnail_known(path) {
        return None;
    }
    let mime = thumbnails::mime_of(path);
    if thumbnails::is_text(&mime) {
        return Some(Preview::Text(thumbnails::text_lines(path, PREVIEW_LINES)));
    }
    let source = if thumbnails::is_picture(&mime) { path.to_path_buf() } else { thumbnails::thumbnail(path, &ext_host::sandbox::thumbnailer_sandbox())? };
    let image = wallpaper::decode_within(&source, wallpaper::Limits::PREVIEW).ok()?;
    Some(Preview::Image(std::sync::Arc::new(wallpaper::thumbnail(&image, 480, 480))))
}

/// Lines of a text preview.
const PREVIEW_LINES: usize = 24;

impl UiBridge {
    pub async fn handle(&self, request: UiRequest) -> zbus::Result<()> {
        let iface = self
            .conn
            .object_server()
            .interface::<_, Shell>(OBJECT_PATH)
            .await?;
        let shell = iface.get().await;
        let emitter = iface.signal_emitter();
        match request {
            UiRequest::Overview(active) => shell.set_overview_from_ui(active, emitter).await,
            UiRequest::Preview(path) => {
                let ui = self.ui.clone();
                tokio::task::spawn_blocking(move || {
                    let image = preview_image(&path);
                    let _ = ui.send(UiEvent::FilePreview(path, image));
                });
                Ok(())
            }
            UiRequest::ListFiles { serial, listing: file_chooser::Listing::Folder(dir) } => {
                // Batch by batch as the folder is read; a worker whose
                // listing is no longer wanted stops.
                let ui = self.ui.clone();
                tokio::task::spawn_blocking(move || {
                    let wanted = || file_chooser::still_wanted(serial);
                    let result = file_chooser::list_batched(&dir, file_chooser::BATCH_EVERY, &wanted, &mut |batch| {
                        let _ = ui.send(UiEvent::FilesListed { serial, entries: Ok(batch), done: false });
                    });
                    let entries = result.map(|()| Vec::new());
                    let _ = ui.send(UiEvent::FilesListed { serial, entries, done: true });
                });
                Ok(())
            }
            UiRequest::Thumbnails { px, paths } => {
                static QUEUE: std::sync::OnceLock<thumbs::Queue> = std::sync::OnceLock::new();
                let ui = self.ui.clone();
                QUEUE.get_or_init(move || thumbs::Queue::start(move |path, px, image| {
                    let _ = ui.send(UiEvent::FileThumb { path, px, image });
                }))
                .want(px, paths);
                Ok(())
            }
            UiRequest::ListFiles { serial, listing } => {
                let ui = self.ui.clone();
                let conn = self.conn.clone();
                tokio::spawn(async move {
                    let entries = match listing {
                        file_chooser::Listing::Search { dir, query, filter } => {
                            let found = helix_settings::files::find(&conn, &dir, &query, filter.as_ref()).await;
                            let entries = tokio::task::spawn_blocking(move || found.into_iter().filter_map(helix_settings::files::Entry::at).collect::<Vec<_>>()).await;
                            entries.map_err(|e| e.to_string())
                        }
                        listing => {
                            let home = std::env::var_os("HOME").map(std::path::PathBuf::from).unwrap_or_else(|| "/".into());
                            tokio::task::spawn_blocking(move || file_chooser::list_blocking(&listing, &home)).await.map_err(|e| e.to_string()).and_then(|r| r)
                        }
                    };
                    let _ = ui.send(UiEvent::FilesListed { serial, entries, done: true });
                });
                Ok(())
            }
            UiRequest::FilesPlaces { recent, trash } => {
                let ui = self.ui.clone();
                tokio::task::spawn_blocking(move || {
                    let home = std::env::var_os("HOME").map(std::path::PathBuf::from).unwrap_or_else(|| "/".into());
                    let _ = ui.send(UiEvent::FilesPlaces(helix_settings::files::user_places(&home, recent, trash)));
                });
                Ok(())
            }
            UiRequest::MakeFolder { serial, path } => {
                let ui = self.ui.clone();
                tokio::task::spawn_blocking(move || {
                    let result = std::fs::create_dir(&path).map(|()| path).map_err(|e| e.to_string());
                    let _ = ui.send(UiEvent::FolderMade { serial, result });
                });
                Ok(())
            }
            UiRequest::Accelerator { action, pressed, time } => {
                shell.accelerator_event(action, pressed, time, emitter).await
            }
            UiRequest::GrabFailed { action } => {
                shell.grab_failed(action);
                Ok(())
            }
            UiRequest::Locked | UiRequest::Unlocked | UiRequest::LockGone => {
                // ActiveChanged comes from the name's owner.
                let saver = self
                    .public
                    .object_server()
                    .interface::<_, screensaver::ScreenSaver>(screensaver::OBJECT_PATH)
                    .await?;
                let locked = request == UiRequest::Locked;
                let object = saver.get().await;
                let result = object.set_locked(locked, saver.signal_emitter()).await;
                // Banners wait while locked and come back after.
                self.center.refresh();
                // Agents are refused while locked.
                self.agent.changed();
                result
            }
            UiRequest::NotificationActivated { id, action } => self.center.activate(&self.public, id, action).await,
            UiRequest::EndDialogAnswer(choice, install) => {
                let dialog = self
                    .conn
                    .object_server()
                    .interface::<_, end_dialog::EndSessionDialog>(end_dialog::OBJECT_PATH)
                    .await?;
                let object = dialog.get().await;
                let failed = object.answer(choice, install, dialog.signal_emitter()).await?;
                if let Some(err) = failed {
                    self.center.notice(tr("Software"), tr("Updates could not be scheduled"), &trf!("Nothing was turned off or restarted. {err}", err = err), "software-update-urgent-symbolic", false);
                }
                Ok(())
            }
            UiRequest::ShortcutsInhibit { id, app_id } => {
                let event = match shortcuts_inhibit::lookup(&self.conn, &app_id).await {
                    Some(allowed) => UiEvent::ShortcutsAnswer { id, allowed },
                    None => UiEvent::AskShortcuts { id, app_id },
                };
                let _ = self.ui.send(event);
                Ok(())
            }
            UiRequest::StoreShortcutsAnswer { app_id, allowed } => {
                if let Err(err) = shortcuts_inhibit::store(&self.conn, &app_id, allowed).await {
                    tracing::warn!(%err, "cannot remember the shortcuts answer");
                }
                Ok(())
            }
            UiRequest::DisplayChangeAnswer { keep } => {
                let dialog = self
                    .conn
                    .object_server()
                    .interface::<_, display_change::DisplayChangeDialog>(display_change::OBJECT_PATH)
                    .await?;
                let object = dialog.get().await;
                let result = object.answer(keep, dialog.signal_emitter()).await;
                result
            }
            UiRequest::Power(action) => {
                let call = |member: &'static str, body: Option<u32>| {
                    let conn = self.conn.clone();
                    async move {
                        let (iface, path, name) = ("org.gnome.SessionManager", "/org/gnome/SessionManager", "org.gnome.SessionManager");
                        match body {
                            Some(mode) => conn.call_method(Some(name), path, Some(iface), member, &(mode,)).await,
                            None => conn.call_method(Some(name), path, Some(iface), member, &()).await,
                        }
                        .map(|_| ())
                    }
                };
                let result = match action {
                    PowerAction::Lock => lock_via(&self.conn).await,
                    PowerAction::Suspend => call("Suspend", None).await,
                    PowerAction::LogOut if locked_down("disable-log-out") => Err(zbus::Error::Failure("logging out is disabled".into())),
                    PowerAction::LogOut => call("Logout", Some(0)).await,
                    PowerAction::SwitchUser if !user_switch::allowed() => Err(zbus::Error::Failure("user switching is disabled".into())),
                    // The session is locked first; without that, no switch.
                    PowerAction::SwitchUser if !lock_and_wait(&self.conn, std::time::Duration::from_secs(3)).await => {
                        Err(zbus::Error::Failure("cannot lock before switching users".into()))
                    }
                    PowerAction::SwitchUser => {
                        match user_switch::bus().await {
                            Some(bus) => match user_switch::manager(&bus).await {
                                Some(manager) => {
                                    tracing::info!(?manager, "switching user");
                                    user_switch::switch(&bus, &manager).await
                                }
                                None => Err(zbus::Error::Failure("no display manager to switch through".into())),
                            },
                            None => Err(zbus::Error::Failure("user switching needs bare hardware".into())),
                        }
                    }
                    PowerAction::Restart => call("Reboot", None).await,
                    PowerAction::PowerOff => call("Shutdown", None).await,
                };
                if let Err(err) = &result {
                    tracing::warn!(%err, ?action, "power action failed");
                }
                Ok(())
            }
            UiRequest::Search { serial, query } => {
                self.search.search(&self.conn, &self.ui, serial, &query).await;
                Ok(())
            }
            UiRequest::SearchLaunch { provider, query } => {
                let (search, conn) = (self.search.clone(), self.conn.clone());
                tokio::spawn(async move { search.launch(&conn, provider, &query).await });
                Ok(())
            }
            UiRequest::SearchActivate { provider, id, query } => {
                let (search, conn) = (self.search.clone(), self.conn.clone());
                tokio::spawn(async move { search.activate(&conn, provider, &id, &query).await });
                Ok(())
            }
            UiRequest::ExtAction(full_id, action) => {
                let host = self.extensions.clone();
                tokio::spawn(async move { host.act(&full_id, action).await });
                Ok(())
            }
            UiRequest::ExtEnable(id, on) => {
                let result = if on { self.extensions.enable(&id, true) } else { self.extensions.disable(&id) };
                if let Err(err) = result {
                    tracing::warn!(id, %err, "cannot change the extension");
                }
                Ok(())
            }
            UiRequest::ExtSetting(id, key, value) => {
                if let Err(err) = self.extensions.set_setting(&id, &key, value) {
                    tracing::warn!(id, key, %err, "cannot change the extension's setting");
                }
                Ok(())
            }
            UiRequest::ExtCommand(command) => {
                let host = self.extensions.clone();
                tokio::spawn(async move {
                    if let Err(err) = host.run_command(&command).await {
                        tracing::warn!(command, %err, "extension command not run");
                    }
                });
                Ok(())
            }
            UiRequest::QuickSettingsOpened => {
                self.extensions.quick_settings_opened();
                Ok(())
            }
            UiRequest::Tray(request) => {
                // Items hear from the watcher's owner.
                let (tray, conn) = (self.tray.clone(), self.public.clone());
                tokio::spawn(async move { tray.request(&conn, request).await });
                Ok(())
            }
            UiRequest::StopAgent(agent) => {
                self.agent.stop(&agent);
                Ok(())
            }
            UiRequest::RestoreChange(id) => {
                let agent = self.agent.clone();
                tokio::spawn(async move {
                    let _ = agent.restore(&id, agent::changes::Cause::RestoreNow).await;
                });
                Ok(())
            }
            UiRequest::StopRecording => {
                let recorder = self.recorder.clone();
                tokio::spawn(async move {
                    recorder.stop().await;
                });
                Ok(())
            }
            UiRequest::QuickSettings(change) => {
                let (conn, ui, center) = (self.conn.clone(), self.ui.clone(), self.center.clone());
                tokio::spawn(async move {
                    match change {
                        QuickChange::Refresh => {}
                        QuickChange::Volume(percent) => shell_keys::set_volume(percent).await,
                        QuickChange::Mute => shell_keys::toggle_mute().await,
                        QuickChange::Brightness(percent) => shell_keys::set_brightness_percent(&conn, percent).await,
                        QuickChange::Toggle(toggle) => match zbus::Connection::system().await {
                            Ok(system) => {
                                if let Err(err) = status::apply(&system, toggle.clone()).await {
                                    tracing::warn!(%err, ?toggle, "cannot change the system setting");
                                    if let status::Toggle::BluetoothPair { name, .. } = &toggle {
                                        let reason = match &err {
                                            zbus::Error::MethodError(_, Some(text), _) => text.clone(),
                                            other => other.to_string(),
                                        };
                                        center.notice(tr("Bluetooth"), &trf!("Cannot pair with {name}", name = name), &reason, "bluetooth-active-symbolic", false);
                                    }
                                }
                            }
                            Err(err) => tracing::warn!(%err, "no system bus"),
                        },
                    }
                    status::changed();
                    let (_, max) = shell_keys::volume_limits();
                    let volume = shell_keys::volume_state().await.map(|(p, m)| (p, m, max));
                    let brightness = shell_keys::brightness_percent(&conn).await;
                    let _ = ui.send(UiEvent::QuickSettings { volume, brightness });
                });
                Ok(())
            }
            UiRequest::ShellKey(action) => {
                // Runs on its own: the screenshot UI waits for the user.
                let (conn, ui, center, recorder) = (self.conn.clone(), self.ui.clone(), self.center.clone(), self.recorder.clone());
                tokio::spawn(async move {
                    let osd = match action {
                        shell_keys::KeyAction::Record => {
                            recorder.key(&conn, &screenshot::Screens::with_notifications(ui.clone(), center)).await;
                            None
                        }
                        shell_keys::KeyAction::Screenshot(screenshot::ScreenshotKey::Ui) => {
                            recorder.screenshot_ui(&conn, &screenshot::Screens::with_notifications(ui.clone(), center), false).await;
                            None
                        }
                        shell_keys::KeyAction::Screenshot(key) => {
                            screenshot::run_key(&screenshot::Screens::with_notifications(ui.clone(), center), key).await;
                            None
                        }
                        shell_keys::KeyAction::Brightness(step) => shell_keys::change_brightness(&conn, step).await,
                        shell_keys::KeyAction::Volume(change) => {
                            let osd = shell_keys::change_volume(change).await;
                            status::changed();
                            osd
                        }
                        shell_keys::KeyAction::Playback(command) => {
                            shell_keys::control_player(&conn, command).await;
                            None
                        }
                        shell_keys::KeyAction::A11y(key) => {
                            tracing::info!(?key, "accessibility key");
                            shell_keys::run_a11y_key(key);
                            None
                        }
                        shell_keys::KeyAction::Launch(key) => {
                            tracing::info!(?key, "launch key");
                            if !extra_keys::launch(key) {
                                let _ = ui.send(UiEvent::Launcher);
                            }
                            None
                        }
                        shell_keys::KeyAction::Session(extra_keys::SessionKey::Lock) => {
                            if let Err(err) = lock_via(&conn).await {
                                tracing::warn!(%err, "cannot lock");
                            }
                            None
                        }
                        shell_keys::KeyAction::Session(key) => {
                            tracing::info!(?key, "session key");
                            extra_keys::session(&conn, key).await;
                            None
                        }
                        shell_keys::KeyAction::Text(key) => {
                            extra_keys::text(key);
                            None
                        }
                        shell_keys::KeyAction::Touchpad(key) => extra_keys::touchpad(key),
                        shell_keys::KeyAction::KbdBacklight(key) => match zbus::Connection::system().await {
                            Ok(system) => extra_keys::keyboard_backlight(&system, key).await,
                            Err(_) => None,
                        },
                        shell_keys::KeyAction::Battery => match zbus::Connection::system().await {
                            Ok(system) => extra_keys::battery(&system).await,
                            Err(_) => None,
                        },
                        shell_keys::KeyAction::PowerButton => {
                            power::act(&conn, power::read().button).await;
                            None
                        }
                        shell_keys::KeyAction::RotationLock => {
                            extra_keys::toggle_orientation_lock();
                            let locked = extra_keys::orientation_locked();
                            Some(Osd {
                                icon: Some(if locked { "rotation-locked-symbolic" } else { "rotation-allowed-symbolic" }.into()),
                                label: Some(if locked { tr("Rotation Locked") } else { tr("Auto Rotate") }.into()),
                                level: None,
                                max_level: 1.0,
                                connector: None,
                            })
                        }
                        shell_keys::KeyAction::Custom(index) => {
                            extra_keys::run_custom(index);
                            None
                        }
                        shell_keys::KeyAction::Eject => {
                            media::eject_drive();
                            Some(Osd { icon: Some("media-eject-symbolic".into()), label: None, level: None, max_level: 1.0, connector: None })
                        }
                        shell_keys::KeyAction::Rfkill(bluetooth_only) => match zbus::Connection::system().await {
                            Ok(system) => {
                                let osd = extra_keys::rfkill(&system, bluetooth_only).await;
                                status::changed();
                                osd
                            }
                            Err(_) => None,
                        },
                    };
                    if let Some(osd) = osd {
                        let _ = ui.send(UiEvent::Osd(osd));
                    }
                });
                Ok(())
            }
            UiRequest::Ime(request) => {
                self.ibus.lock().await.handle(request).await;
                Ok(())
            }
            UiRequest::NotificationDismissed { id } => {
                self.center
                    .close(&self.public, id, notify_store::CloseReason::Dismissed)
                    .await
            }
            UiRequest::BannerHeld { id, held } => {
                self.center.hold_banner(id, held);
                Ok(())
            }
            UiRequest::NotificationListOpened => {
                self.center.mark_seen();
                Ok(())
            }
            UiRequest::NotificationsCleared => self.center.clear(&self.public).await,
            UiRequest::SetDoNotDisturb(on) => {
                notifications::set_do_not_disturb(on);
                Ok(())
            }
            UiRequest::RunningApps(apps) => {
                portal_dialog::set_running(&self.conn, apps).await;
                introspect::changed(&self.conn, true).await;
                Ok(())
            }
            UiRequest::WindowsChanged => {
                introspect::changed(&self.conn, false).await;
                Ok(())
            }
            UiRequest::LockArt(url) => {
                let ui = self.ui.clone();
                tokio::task::spawn_blocking(move || {
                    let art = media_art::fetch(&url);
                    let _ = ui.send(UiEvent::LockArt(url, art));
                });
                Ok(())
            }
            UiRequest::LockIdentity(login) => {
                let ui = self.ui.clone();
                tokio::spawn(async move {
                    let system = zbus::Connection::system().await.ok();
                    let identity = user_identity::read(system.as_ref(), &login).await;
                    let _ = ui.send(UiEvent::LockIdentity(Box::new(identity)));
                });
                Ok(())
            }
            UiRequest::LockBlockers => {
                let blockers = end_dialog::logout_blockers(&self.conn).await;
                let _ = self.ui.send(UiEvent::LockBlockers(blockers));
                Ok(())
            }
            UiRequest::LockPower(action) => {
                // Confirmed already: the end-session dialog answers at once.
                let (kind, member) = match action {
                    PowerAction::Restart => (end_dialog::KIND_RESTART, "Reboot"),
                    PowerAction::PowerOff => (end_dialog::KIND_POWER_OFF, "Shutdown"),
                    _ => return Ok(()),
                };
                end_dialog::preconfirm(kind);
                if let Err(err) = self.conn.call_method(Some("org.gnome.SessionManager"), "/org/gnome/SessionManager", Some("org.gnome.SessionManager"), member, &()).await {
                    tracing::warn!(%err, member, "cannot end the session from the lock screen");
                    end_dialog::preconfirm_clear();
                }
                Ok(())
            }
            UiRequest::RenameFolder { id, name } => {
                let ui = self.ui.clone();
                tokio::spawn(async move {
                    let _turn = prompt::turn().await;
                    let p = prompt::Prompt {
                        title: tr("Rename Folder").into(),
                        entry: Some((tr("Folder name").into(), name)),
                        continue_label: tr("Rename").into(),
                        cancel_label: tr("Cancel").into(),
                        ..Default::default()
                    };
                    let answer = prompt::ask(&ui, p).await;
                    prompt::done(&ui);
                    if let prompt::Answer::Continue { entry: Some(new), .. } = answer {
                        let new = new.trim();
                        if !new.is_empty() {
                            favorites::rename_folder(&id, new);
                            let _ = ui.send(UiEvent::FoldersChanged);
                        }
                    }
                });
                Ok(())
            }
            UiRequest::RunDialog => {
                tokio::spawn(run_dialog::run(self.ui.clone(), self.extensions.clone()));
                Ok(())
            }
            UiRequest::WindowAttention { id, wanting, title, app_id } => {
                let mut shown = self.attention_notices.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(notice) = shown.remove(&id) {
                    self.center.withdraw(notice);
                }
                if wanting {
                    shown.insert(id, self.center.window_ready(id, &title, &app_id));
                }
                Ok(())
            }
            UiRequest::LockMedia(command) => {
                let (conn, ui) = (self.conn.clone(), self.ui.clone());
                tokio::spawn(async move {
                    if let Some(command) = command {
                        shell_keys::control_player(&conn, command).await;
                        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                    }
                    let _ = ui.send(UiEvent::LockMedia(calendar::player(&conn).await));
                });
                Ok(())
            }
            UiRequest::BreakAnswer(answer) => {
                wellbeing::answer(answer);
                Ok(())
            }
            UiRequest::Calendar { from, to } => {
                let (conn, ui) = (self.conn.clone(), self.ui.clone());
                tokio::spawn(async move {
                    let data = calendar::read(&conn, from, to).await;
                    let _ = ui.send(UiEvent::Calendar(Box::new(data)));
                });
                Ok(())
            }
            UiRequest::Media { command, from, to } => {
                let (conn, ui) = (self.conn.clone(), self.ui.clone());
                tokio::spawn(async move {
                    shell_keys::control_player(&conn, command).await;
                    // Players update their state a moment later.
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                    let data = calendar::read(&conn, from, to).await;
                    let _ = ui.send(UiEvent::Calendar(Box::new(data)));
                });
                Ok(())
            }
            UiRequest::SetClickType(name) => {
                let conn = self.conn.clone();
                tokio::spawn(async move { click_type::set(&conn, &name).await });
                Ok(())
            }
            UiRequest::QuickItem(list, id) => {
                let conn = self.conn.clone();
                tokio::spawn(async move {
                    if let Err(err) = launcher_entry::activate_quick_item(&conn, &list, id).await {
                        tracing::info!(%err, "the app did not take the quicklist choice");
                    }
                });
                Ok(())
            }
            UiRequest::OpenUri(uri) => {
                notifications::open_uri(&uri);
                Ok(())
            }
            UiRequest::EmptyTrash => {
                let ui = self.ui.clone();
                tokio::spawn(async move {
                    let prompt = prompt::Prompt {
                        title: tr("Empty Trash?").into(),
                        message: tr("All items in the Trash will be permanently deleted.").into(),
                        continue_label: tr("Empty Trash").into(),
                        cancel_label: tr("Cancel").into(),
                        ..prompt::Prompt::default()
                    };
                    let _turn = prompt::turn().await;
                    let answer = prompt::ask(&ui, prompt).await;
                    prompt::done(&ui);
                    if matches!(answer, prompt::Answer::Continue { .. }) {
                        media::trash_request(true);
                    }
                });
                Ok(())
            }
        }
    }
}

/// Ask our own ScreenSaver object to lock.
/// Lock, then wait (up to `timeout`) until the lock screen is shown.
/// Returns whether the session is locked.
pub async fn lock_and_wait(conn: &Connection, timeout: std::time::Duration) -> bool {
    if let Err(err) = lock_via(conn).await {
        tracing::warn!(%err, "cannot lock");
        return false;
    }
    let Ok(saver) = conn
        .object_server()
        .interface::<_, screensaver::ScreenSaver>(screensaver::OBJECT_PATH)
        .await
    else {
        return false;
    };
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if screensaver::status(&saver.get().await.status).locked() {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            tracing::warn!("the lock screen did not appear in time");
            return false;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

/// `org.gnome.desktop.peripherals.mouse drag-threshold`: how far (pixels)
/// the pointer moves, button down, before a drag starts (8 without it).
pub fn drag_threshold() -> f64 {
    const MOUSE: &str = "org.gnome.desktop.peripherals.mouse";
    if !helix_settings::has_schema(MOUSE) {
        return 8.0;
    }
    let s = helix_settings::Settings::new(MOUSE);
    if s.settings_schema().is_some_and(|x| x.has_key("drag-threshold")) {
        f64::from(s.int("drag-threshold").clamp(1, 400))
    } else {
        8.0
    }
}

/// A click on one of the shell's own controls: the `button-pressed` sound
/// with input feedback sounds on.
pub fn click_feedback() {
    if sound::input_feedback() {
        sound::play(&sound::Sound::Name("button-pressed".into()));
    }
}

/// A boolean key of `org.gnome.desktop.screensaver` (`default` without it).
pub fn screensaver_flag(key: &str, default: bool) -> bool {
    const SCREENSAVER: &str = "org.gnome.desktop.screensaver";
    if !helix_settings::has_schema(SCREENSAVER) {
        return default;
    }
    let s = helix_settings::Settings::new(SCREENSAVER);
    if s.settings_schema().is_some_and(|schema| schema.has_key(key)) {
        s.boolean(key)
    } else {
        default
    }
}

/// Whether the administrator turned `key` of `org.gnome.desktop.lockdown`
/// on (helixdesktop/spec `contracts/gsettings/org.gnome.desktop.lockdown.md`).
pub fn locked_down(key: &str) -> bool {
    const LOCKDOWN: &str = "org.gnome.desktop.lockdown";
    helix_settings::has_schema(LOCKDOWN) && helix_settings::Settings::new(LOCKDOWN).boolean(key)
}

pub async fn lock_via(conn: &Connection) -> zbus::Result<()> {
    let saver = conn
        .object_server()
        .interface::<_, screensaver::ScreenSaver>(screensaver::OBJECT_PATH)
        .await?;
    let object = saver.get().await;
    let result = object
        .request_lock()
        .map_err(|e| zbus::Error::Failure(format!("cannot lock: {e}")));
    result
}
