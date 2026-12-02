//! The app grid's order and its settings (helixdesktop/spec
//! `contracts/wayland/README.md`, "App grid", "Order", and
//! `contracts/gsettings/org.helixdesktop.shell.md`,
//! `app-grid-custom-order`): alphabetical by default, whatever
//! `app-picker-layout` holds; custom once the user rearranges; "Sort
//! Alphabetically" turns the custom order off and resets the layout. And
//! names sort in a real locale's collation order. Runs in its own process,
//! with Helix's schema compiled into a scratch directory and the memory
//! settings backend.

use helix_shell::app_grid::{self, Order};

fn ids(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

#[test]
fn order_follows_its_settings() {
    let tmp = std::env::temp_dir().join(format!("helix-grid-order-{}", std::process::id()));
    let schemas = tmp.join("schemas");
    std::fs::create_dir_all(&schemas).unwrap();
    let data = concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/org.helixdesktop.shell.gschema.xml");
    std::fs::copy(data, schemas.join("org.helixdesktop.shell.gschema.xml")).unwrap();
    let Ok(status) = std::process::Command::new("glib-compile-schemas").arg(&schemas).status() else {
        eprintln!("glib-compile-schemas is not installed; skipping");
        return;
    };
    assert!(status.success());
    // SAFETY: this test binary runs this one test, before any GLib use.
    unsafe {
        std::env::set_var("GSETTINGS_SCHEMA_DIR", &schemas);
        std::env::set_var("GSETTINGS_BACKEND", "memory");
    }
    helix_settings::prepare_gio();
    let shell = helix_settings::Schema::open("org.helixdesktop.shell");
    assert_eq!(shell.get::<bool>("app-grid-custom-order"), Some(false), "off by default");
    assert_eq!(app_grid::order(), Order::Alphabetical);

    // GNOME Shell's layout (when its schema is installed) does not count.
    let has_gnome = helix_settings::has_schema("org.gnome.shell");
    let stale = vec![ids(&["zed.desktop", "atlas.desktop"])];
    if has_gnome {
        app_grid::write(&stale);
        assert_eq!(app_grid::read(), stale);
    } else {
        eprintln!("org.gnome.shell is not installed; app-picker-layout not checked");
    }
    assert_eq!(app_grid::order(), Order::Alphabetical, "a layout GNOME left behind");

    // Rearranged: the custom order, kept in Helix's key.
    assert!(app_grid::set_order(Order::Custom));
    assert_eq!(shell.get::<bool>("app-grid-custom-order"), Some(true));
    assert_eq!(app_grid::order(), Order::Custom);
    if has_gnome {
        assert_eq!(app_grid::read(), stale, "the layout kept while custom");
    }

    // "Sort Alphabetically": off again, the layout reset.
    assert!(app_grid::set_order(Order::Alphabetical));
    assert_eq!(app_grid::order(), Order::Alphabetical);
    assert_eq!(shell.get::<bool>("app-grid-custom-order"), Some(false));
    if has_gnome {
        assert_ne!(app_grid::read(), stale, "app-picker-layout reset");
        let s = helix_settings::Settings::new("org.gnome.shell");
        assert!(s.inner().and_then(|g| gio::prelude::SettingsExt::user_value(g, "app-picker-layout")).is_none(), "back to its default");
    }

    // In a real locale (when one is installed): its collation order,
    // case-insensitive, accented letters with their base letters.
    // SAFETY: one thread uses the locale here.
    let set = ["en_US.UTF-8", "en_US.utf8", "fr_FR.UTF-8", "de_DE.UTF-8", "en_GB.UTF-8"]
        .iter()
        .any(|l| unsafe { !libc::setlocale(libc::LC_ALL, std::ffi::CString::new(*l).unwrap().as_ptr()).is_null() });
    if set {
        let mut names = vec!["Files", "Éditeur", "document", "Zed", "apple", "Banana"];
        app_grid::sort_by_name(&mut names, |n| n, |n| n);
        assert_eq!(names, ["apple", "Banana", "document", "Éditeur", "Files", "Zed"]);
    } else {
        eprintln!("no UTF-8 locale with collation rules is installed; locale order not checked");
    }
    let _ = std::fs::remove_dir_all(&tmp);
}
