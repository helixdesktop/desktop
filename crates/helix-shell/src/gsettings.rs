//! Writing settings without waiting for dconf on the UI thread
//! (helixdesktop/desktop#311).
//!
//! `g_settings_sync()` waits until dconf-service has answered every write
//! made so far. On the UI thread that froze the shell for seconds when
//! dconf-service was slow (a dock favorite dragged into a new place). A
//! write is seen by the shell's own reads at once anyway; the sync only
//! makes sure it reaches the disk, so on the UI thread it runs on a
//! thread of its own instead.

/// Make the settings written so far reach dconf: at once off the UI
/// thread, and without waiting on it.
pub fn sync() {
    if crate::watchdog::on_ui_thread() {
        let spawned = std::thread::Builder::new().name("gsettings-sync".into()).spawn(gio::Settings::sync);
        if let Err(err) = spawned {
            tracing::warn!(%err, "cannot start a thread to save settings; they are saved when dconf gets to them");
        }
    } else {
        gio::Settings::sync();
    }
}
