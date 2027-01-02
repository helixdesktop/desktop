//! Saving the favorites doesn't wait for dconf (helixdesktop/desktop#311).
//! Reordering a dock favorite froze the shell for 5.6 s, its UI thread
//! waiting on a lock: `g_settings_sync()` after the write waits until
//! dconf-service has answered it, and dconf-service was slow. Here the
//! real dconf backend writes to a fake `ca.desrt.dconf` on a private bus
//! that answers each write after 3 s: saving the favorites from the UI
//! thread must still return at once, with the new list readable, and the
//! write must still reach dconf.
//!
//! One test in its own binary: GSettings' backend and the session bus are
//! chosen once per process. Skipped without dbus-daemon, the dconf GIO
//! module or glib-compile-schemas.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use helix_test_support::TestBus;

/// How long the fake dconf-service takes to answer a write.
const SLOW: Duration = Duration::from_secs(3);

struct Writer {
    changes: Arc<AtomicUsize>,
}

#[zbus::interface(name = "ca.desrt.dconf.Writer")]
impl Writer {
    async fn change(&self, _blob: Vec<u8>) -> String {
        tokio::time::sleep(SLOW).await;
        let n = self.changes.fetch_add(1, Ordering::SeqCst);
        format!("tag{n}")
    }

    async fn init(&self) {}
}

const SCHEMA: &str = r#"<schemalist>
  <schema id="org.gnome.shell" path="/org/gnome/shell/">
    <key name="favorite-apps" type="as"><default>[]</default></key>
  </schema>
</schemalist>
"#;

#[test]
fn saving_favorites_does_not_wait_for_dconf() {
    let dconf = ["/usr/lib/x86_64-linux-gnu/gio/modules/libdconfsettings.so", "/usr/lib/aarch64-linux-gnu/gio/modules/libdconfsettings.so", "/usr/lib64/gio/modules/libdconfsettings.so", "/usr/lib/gio/modules/libdconfsettings.so"];
    if !dconf.iter().any(|p| std::path::Path::new(p).exists()) {
        eprintln!("no dconf GIO module; skipped");
        return;
    }
    let Some(bus) = TestBus::start() else { return };
    let dir = std::env::temp_dir().join(format!("helix-favorites-dconf-{}", std::process::id()));
    let schemas = dir.join("schemas");
    std::fs::create_dir_all(&schemas).unwrap();
    std::fs::create_dir_all(dir.join("config")).unwrap();
    std::fs::create_dir_all(dir.join("run")).unwrap();
    std::fs::write(schemas.join("org.gnome.shell.gschema.xml"), SCHEMA).unwrap();
    match std::process::Command::new("glib-compile-schemas").arg(&schemas).status() {
        Ok(s) if s.success() => {}
        _ => {
            eprintln!("glib-compile-schemas is missing or failed; skipped");
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
    }
    // Before anything uses GIO (one test in this binary, so no other
    // thread reads the environment meanwhile).
    std::env::set_var("GSETTINGS_BACKEND", "dconf");
    std::env::set_var("GSETTINGS_SCHEMA_DIR", &schemas);
    std::env::set_var("DBUS_SESSION_BUS_ADDRESS", bus.address());
    std::env::set_var("XDG_CONFIG_HOME", dir.join("config"));
    std::env::set_var("XDG_RUNTIME_DIR", dir.join("run"));

    // The fake dconf-service, on its own thread.
    let changes = Arc::new(AtomicUsize::new(0));
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let served = changes.clone();
    let builder = bus.builder();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async move {
            let conn = builder
                .name("ca.desrt.dconf")
                .unwrap()
                .serve_at("/ca/desrt/dconf/Writer/user", Writer { changes: served })
                .unwrap()
                .build()
                .await
                .expect("the fake dconf-service");
            ready_tx.send(()).unwrap();
            std::future::pending::<()>().await;
            drop(conn);
        });
    });
    ready_rx.recv_timeout(Duration::from_secs(10)).expect("the fake dconf-service started");

    // GIO's connections to the bus end the process (they raise SIGTERM)
    // when this test's bus goes away at the end; the one test here has
    // no use for the signal.
    // SAFETY: setting a signal's disposition to ignored.
    unsafe { libc::signal(libc::SIGTERM, libc::SIG_IGN) };

    // The backend really is dconf (not a fallback that never waits).
    let backend = gio::SettingsBackend::default();
    let kind = gio::prelude::ObjectExt::type_(&backend).name().to_owned();
    assert!(kind.contains("DConf"), "the GSettings backend is {kind}");

    // Saved from the UI thread, as the dock does.
    helix_shell::watchdog::start();
    let list = vec!["org.example.B.desktop".to_owned(), "org.example.A.desktop".to_owned()];
    let started = Instant::now();
    helix_shell::favorites::set_favorites(&list);
    let took = started.elapsed();
    assert!(took < Duration::from_millis(500), "saving the favorites waited {took:?} for dconf");
    assert_eq!(helix_shell::favorites::favorites(), list, "the new order is read back at once");

    // And the write still reaches dconf.
    let deadline = Instant::now() + SLOW + Duration::from_secs(5);
    while changes.load(Ordering::SeqCst) == 0 {
        assert!(Instant::now() < deadline, "the favorites never reached dconf");
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(bus);
    let _ = std::fs::remove_dir_all(&dir);
}
