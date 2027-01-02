//! The app grid's layout (helixdesktop/spec `contracts/wayland/README.md`,
//! "App grid", "Order"): pages of apps and folders, alphabetical until the
//! user rearranges them in Helix (`org.helixdesktop.shell
//! app-grid-custom-order`), then as kept in `org.gnome.shell
//! app-picker-layout`.

use gio::glib::{CollationKey, Variant, VariantDict};

/// Pages of item ids: an app's desktop file id, or a folder's id.
pub type Pages = Vec<Vec<String>>;

const SHELL: &str = "org.gnome.shell";
const KEY: &str = "app-picker-layout";
const HELIX_SHELL: &str = "org.helixdesktop.shell";
const CUSTOM: &str = "app-grid-custom-order";

/// How the grid orders its items.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Order {
    /// By name (the default): see [`sort_by_name`].
    #[default]
    Alphabetical,
    /// As the user arranged them in Helix (`app-picker-layout`); new
    /// items at their alphabetical place among their neighbours.
    Custom,
}

/// The order the user chose: custom once `app-grid-custom-order` is on
/// (a layout GNOME Shell left behind does not count). Alphabetical
/// without the key (an older installed schema).
pub fn order() -> Order {
    if helix_settings::Schema::open(HELIX_SHELL).get_or(CUSTOM, false) { Order::Custom } else { Order::Alphabetical }
}

/// Switch to `order`, kept in `app-grid-custom-order`; going back to
/// alphabetical also resets `app-picker-layout` ("Sort Alphabetically").
/// False when the key cannot be written (an older installed schema).
pub fn set_order(order: Order) -> bool {
    let done = helix_settings::Schema::open(HELIX_SHELL).set(CUSTOM, order == Order::Custom);
    if order == Order::Alphabetical && helix_settings::has_schema(SHELL) {
        let s = helix_settings::Settings::new(SHELL);
        if s.settings_schema().is_some_and(|x| x.has_key(KEY)) {
            s.reset(KEY);
        }
    }
    crate::gsettings::sync();
    done
}

/// What an item's shown name sorts by: case-insensitive and in the
/// locale's collation order (`g_utf8_collate_key`). Where the locale
/// collates by code point (C, POSIX), accents are ignored first, so that
/// "Éditeur" still sorts between "Document" and "Files"; ties are then
/// broken by the accents, the case and finally the name as written.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct SortKey(CollationKey, CollationKey, String);

/// Whether the locale's collation orders accented letters with their
/// base letters (a real locale), unlike C or POSIX.
fn locale_collates() -> bool {
    CollationKey::from("é") < CollationKey::from("f")
}

/// `s` with its combining marks (accents) taken off (decomposed, NFD).
fn without_marks(s: &str) -> String {
    gio::glib::normalize(s, gio::glib::NormalizeMode::Default)
        .chars()
        // SAFETY: a pure function of a code point.
        .filter(|&c| unsafe { gio::glib::ffi::g_unichar_ismark(c as u32) } == 0)
        .collect()
}

fn sort_key_with(name: &str, collates: bool) -> SortKey {
    let folded = gio::glib::casefold(name).to_string();
    let primary = if collates { folded.clone() } else { without_marks(&folded) };
    SortKey(CollationKey::from(primary), CollationKey::from(folded), name.to_owned())
}

/// See [`SortKey`].
pub fn sort_key(name: &str) -> SortKey {
    sort_key_with(name, locale_collates())
}

/// Sort `items` by the name `name` gives (see [`SortKey`]), then by `id`.
pub fn sort_by_name<T>(items: &mut [T], name: impl Fn(&T) -> &str, id: impl Fn(&T) -> &str) {
    let collates = locale_collates();
    items.sort_by_cached_key(|item| (sort_key_with(name(item), collates), id(item).to_owned()));
}

/// `app-picker-layout` (`aa{sv}`: per page, item id → `{position: i}`)
/// as pages ordered by position.
pub fn parse(value: &Variant) -> Pages {
    let mut pages = Vec::new();
    for page in value.iter() {
        let mut items: Vec<(i32, String)> = Vec::new();
        for entry in page.iter() {
            let Some(id) = entry.child_value(0).str().map(str::to_owned) else { continue };
            let props = entry.child_value(1).as_variant().unwrap_or(entry.child_value(1));
            let position = VariantDict::new(Some(&props)).lookup::<i32>("position").ok().flatten().unwrap_or(i32::MAX);
            items.push((position, id));
        }
        items.sort();
        pages.push(items.into_iter().map(|(_, id)| id).collect());
    }
    pages
}

/// `pages` as `app-picker-layout`.
pub fn to_variant(pages: &Pages) -> Variant {
    let ty = gio::glib::VariantTy::new("a{sv}").expect("type");
    let pages: Vec<Variant> = pages
        .iter()
        .map(|page| {
            let dict = VariantDict::new(None);
            for (i, id) in page.iter().enumerate() {
                let props = VariantDict::new(None);
                props.insert("position", i as i32);
                dict.insert_value(id, &props.end());
            }
            dict.end()
        })
        .collect();
    Variant::array_from_iter_with_type(ty, pages)
}

pub fn read() -> Pages {
    if !helix_settings::has_schema(SHELL) {
        return Vec::new();
    }
    let s = helix_settings::Settings::new(SHELL);
    if !s.settings_schema().is_some_and(|x| x.has_key(KEY)) {
        return Vec::new();
    }
    parse(&s.value(KEY))
}

pub fn write(pages: &Pages) {
    if !helix_settings::has_schema(SHELL) {
        return;
    }
    let s = helix_settings::Settings::new(SHELL);
    if s.settings_schema().is_some_and(|x| x.has_key(KEY)) {
        let _ = s.set_value(KEY, &to_variant(pages));
        crate::gsettings::sync();
    }
}

/// How many items a page holds: the first page can hold fewer (a row
/// less while the "Recent" row shows above it).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PerPage {
    pub first: usize,
    pub rest: usize,
}

impl PerPage {
    /// Every page alike.
    pub fn uniform(n: usize) -> Self {
        Self { first: n, rest: n }
    }

    /// What page `page` holds (at least one).
    pub fn of(self, page: usize) -> usize {
        if page == 0 { self.first } else { self.rest }.max(1)
    }
}

impl From<usize> for PerPage {
    fn from(n: usize) -> Self {
        Self::uniform(n)
    }
}

/// The "Recent" row: of `recent` (desktop file ids, the latest first), the
/// apps that are `shown` (installed and listed by the launcher), each once,
/// at most `cols`.
pub fn recent_row(recent: &[String], shown: impl Fn(&str) -> bool, cols: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for id in recent {
        if out.len() == cols {
            break;
        }
        if shown(id) && !out.contains(id) {
            out.push(id.clone());
        }
    }
    out
}

/// Pages no longer than they hold: longer ones spill into the next.
fn spill(mut pages: Pages, per: PerPage) -> Pages {
    let mut i = 0;
    while i < pages.len() {
        let per_page = per.of(i);
        if pages[i].len() > per_page {
            let rest = pages[i].split_off(per_page);
            if i + 1 == pages.len() {
                pages.push(Vec::new());
            }
            let mut next = rest;
            next.append(&mut pages[i + 1]);
            pages[i + 1] = next;
        }
        i += 1;
    }
    pages.retain(|p| !p.is_empty());
    pages
}

/// The grid for `items` (id, name) in `order`, at most `per_page` a page.
/// Alphabetical: every item by name ([`sort_by_name`]), `saved` unused.
/// Custom: the items' `saved` places (items no longer there dropped);
/// each new item goes before the first item of the layout whose name
/// sorts after its own (else at the end of the last page).
pub fn arrange(saved: &Pages, items: &[(String, String)], per_page: impl Into<PerPage>, order: Order) -> Pages {
    let mut sorted: Vec<&(String, String)> = items.iter().collect();
    sort_by_name(&mut sorted, |(_, name)| name, |(id, _)| id);
    let mut pages: Pages = match order {
        Order::Alphabetical => vec![sorted.into_iter().map(|(id, _)| id.clone()).collect()],
        Order::Custom => {
            let collates = locale_collates();
            let keys: std::collections::HashMap<&String, (SortKey, &String)> = items.iter().map(|(id, name)| (id, (sort_key_with(name, collates), id))).collect();
            let key = |id: &String| keys.get(id);
            let mut pages: Pages = saved.iter().map(|p| p.iter().filter(|id| key(id).is_some()).cloned().collect()).collect();
            pages.retain(|p| !p.is_empty());
            if pages.is_empty() {
                pages.push(Vec::new());
            }
            let placed: Vec<&String> = saved.iter().flatten().collect();
            for (id, _) in sorted.into_iter().filter(|(id, _)| !placed.contains(&id)) {
                let mine = &keys[id];
                let after = pages.iter().enumerate().find_map(|(p, page)| page.iter().position(|other| key(other).is_some_and(|k| k > mine)).map(|i| (p, i)));
                match after {
                    Some((p, i)) => pages[p].insert(i, id.clone()),
                    None => pages.last_mut().expect("one page").push(id.clone()),
                }
            }
            pages
        }
    };
    pages.retain(|p| !p.is_empty());
    spill(pages, per_page.into())
}

/// `pages` with `id` moved to `index` of page `page` (a new last page when
/// `page` is past the end).
pub fn move_item(pages: &Pages, id: &str, page: usize, index: usize, per_page: impl Into<PerPage>) -> Pages {
    let mut out: Pages = pages.clone();
    let mut from = None;
    for (p, items) in out.iter_mut().enumerate() {
        if let Some(i) = items.iter().position(|x| x == id) {
            items.remove(i);
            from = Some((p, i));
        }
    }
    while out.len() <= page {
        out.push(Vec::new());
    }
    // Within one page, later places shift down by one.
    let index = match from {
        Some((p, i)) if p == page && i < index => index - 1,
        _ => index,
    };
    let target = &mut out[page];
    target.insert(index.min(target.len()), id.to_owned());
    spill(out, per_page.into())
}

/// `pages` without `id`.
pub fn remove(pages: &Pages, id: &str) -> Pages {
    let mut out: Pages = pages.iter().map(|p| p.iter().filter(|x| *x != id).cloned().collect()).collect();
    out.retain(|p| !p.is_empty());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn items(v: &[(&str, &str)]) -> Vec<(String, String)> {
        v.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
    }

    #[test]
    fn round_trip() {
        let pages = vec![ids(&["b.desktop", "Utilities", "a.desktop"]), ids(&["c.desktop"])];
        assert_eq!(parse(&to_variant(&pages)), pages);
        assert_eq!(to_variant(&pages).type_().as_str(), "aa{sv}");
    }

    #[test]
    fn arranging() {
        let saved = vec![ids(&["b.desktop", "gone.desktop", "a.desktop"])];
        let all = items(&[("a.desktop", "Atlas"), ("b.desktop", "Bee"), ("z.desktop", "Zed"), ("c.desktop", "Crab")]);
        assert_eq!(arrange(&saved, &all, 3, Order::Custom), [ids(&["b.desktop", "a.desktop", "c.desktop"]), ids(&["z.desktop"])]);
        assert_eq!(arrange(&Vec::new(), &all, 10, Order::Custom), [ids(&["a.desktop", "b.desktop", "c.desktop", "z.desktop"])], "nothing saved: by name");
        assert_eq!(arrange(&saved, &all, 10, Order::Alphabetical), [ids(&["a.desktop", "b.desktop", "c.desktop", "z.desktop"])]);
        assert!(arrange(&saved, &[], 10, Order::Custom).is_empty());
    }

    /// The reporter's case (desktop#321): GNOME Shell left a layout of
    /// five pages behind (an old order with apps since removed, GNOME's
    /// defaults on top of the first page, every newer app on the last).
    /// Without a custom order of the user's in Helix the grid is
    /// alphabetical at once: folders among the apps by their names.
    #[test]
    fn alphabetical_despite_a_stale_gnome_layout() {
        let stale = vec![
            ids(&["org.gnome.clocks.desktop", "io.bassi.Showtime.desktop", "org.gnome.Snapshot.desktop", "Utilities", "yelp.desktop", "gone-a.desktop", "firefox.desktop"]),
            ids(&["gone-b.desktop", "gimp.desktop", "org.gnome.Calculator.desktop"]),
            ids(&["gone-c.desktop", "org.gnome.Maps.desktop"]),
            ids(&["org.gnome.Weather.desktop"]),
            ids(&["org.helixdesktop.Files.desktop", "org.helixdesktop.Terminal.desktop", "zed.desktop"]),
        ];
        let all = items(&[
            ("org.gnome.clocks.desktop", "Clocks"),
            ("io.bassi.Showtime.desktop", "Showtime"),
            ("org.gnome.Snapshot.desktop", "Snapshot"),
            ("Utilities", "Utilities"),
            ("yelp.desktop", "Help"),
            ("firefox.desktop", "Firefox"),
            ("gimp.desktop", "GNU Image Manipulation Program"),
            ("org.gnome.Calculator.desktop", "Calculator"),
            ("org.gnome.Maps.desktop", "Maps"),
            ("org.gnome.Weather.desktop", "Weather"),
            ("org.helixdesktop.Files.desktop", "Files"),
            ("org.helixdesktop.Terminal.desktop", "Terminal"),
            ("zed.desktop", "Zed"),
            ("Office", "Office"),
            ("org.example.new.desktop", "atlas"),
        ]);
        let pages = arrange(&stale, &all, 6, Order::Alphabetical);
        let flat: Vec<&str> = pages.iter().flatten().map(|id| all.iter().find(|(i, _)| i == id).unwrap().1.as_str()).collect();
        assert_eq!(flat, ["atlas", "Calculator", "Clocks", "Files", "Firefox", "GNU Image Manipulation Program", "Help", "Maps", "Office", "Showtime", "Snapshot", "Terminal", "Utilities", "Weather", "Zed"]);
        assert_eq!(pages.iter().map(Vec::len).collect::<Vec<_>>(), [6, 6, 3], "full pages from the first");
    }

    /// Rearranged in Helix: the layout is kept as moved, and saved and
    /// read back it stays so.
    #[test]
    fn custom_order_kept_after_a_drag() {
        let all = items(&[("a", "Atlas"), ("b", "Bee"), ("c", "Crab"), ("d", "Dog")]);
        let alpha = arrange(&Vec::new(), &all, 3, Order::Alphabetical);
        assert_eq!(alpha, [ids(&["a", "b", "c"]), ids(&["d"])]);
        let moved = move_item(&alpha, "d", 0, 0, 3);
        assert_eq!(moved, [ids(&["d", "a", "b"]), ids(&["c"])]);
        let saved = parse(&to_variant(&moved));
        assert_eq!(arrange(&saved, &all, 3, Order::Custom), moved, "the custom order as saved");
        assert_eq!(arrange(&saved, &all, 3, Order::Alphabetical), alpha, "sorted again");
    }

    /// In a custom order a new app goes before the first item whose name
    /// sorts after its own, on that item's page; after them all, at the
    /// end of the last page.
    #[test]
    fn new_apps_placed_alphabetically_in_a_custom_order() {
        let saved = vec![ids(&["c", "a"]), ids(&["e", "g"])];
        let all = items(&[("a", "Atlas"), ("c", "Crab"), ("e", "Eel"), ("g", "Gnu"), ("d", "dog"), ("z", "Zebra"), ("b", "Bee"), ("f", "Folder")]);
        // Bee: before Crab (the first item after it); dog: before Eel;
        // Folder: before Gnu; Zebra: at the end.
        assert_eq!(arrange(&saved, &all, 10, Order::Custom), [ids(&["b", "c", "a"]), ids(&["d", "e", "f", "g", "z"])]);
        // A full page spills into the next.
        assert_eq!(arrange(&saved, &all, 3, Order::Custom), [ids(&["b", "c", "a"]), ids(&["d", "e", "f"]), ids(&["g", "z"])]);
    }

    /// Names sort case-insensitively and in the locale's order; accented
    /// letters with their base letters (also where the locale collates
    /// by code point); ties by id.
    #[test]
    fn locale_aware_names() {
        let mut names = vec![("1", "Files"), ("2", "Éditeur"), ("3", "document"), ("4", "Zed"), ("5", "apple"), ("6", "Banana"), ("7", "éclair"), ("8", "Document")];
        sort_by_name(&mut names, |(_, n)| n, |(id, _)| id);
        let order: Vec<&str> = names.iter().map(|(_, n)| *n).collect();
        let at = |n: &str| order.iter().position(|x| *x == n).unwrap();
        assert!(at("apple") < at("Banana") && at("Banana") < at("document"), "{order:?}");
        assert!(at("document") < at("Éditeur") && at("Éditeur") < at("Files") && at("Files") < at("Zed"), "{order:?}");
        assert!(at("Document") < at("Éditeur") && at("éclair") < at("Éditeur"), "{order:?}");
        // The fallback for code-point locales on its own.
        assert_eq!(without_marks("éditeur"), "editeur");
        let key = |n: &str| sort_key_with(n, false);
        assert!(key("Document") < key("Éditeur") && key("Éditeur") < key("Files"));
        assert!(key("apple") < key("Banana") && key("banana") < key("Cherry"));
        assert!(key("Éditeur") != key("editeur"), "accents still tell them apart");
    }

    #[test]
    fn moving() {
        let pages = vec![ids(&["a", "b", "c"]), ids(&["d"])];
        assert_eq!(move_item(&pages, "a", 0, 3, 3), [ids(&["b", "c", "a"]), ids(&["d"])]);
        assert_eq!(move_item(&pages, "d", 0, 0, 3), [ids(&["d", "a", "b"]), ids(&["c"])]);
        assert_eq!(move_item(&pages, "a", 2, 0, 3), [ids(&["b", "c"]), ids(&["d"]), ids(&["a"])]);
        assert_eq!(remove(&pages, "d"), [ids(&["a", "b", "c"])]);
    }

    #[test]
    fn recent_row_order_and_limit() {
        let installed = ["a.desktop", "b.desktop", "c.desktop", "d.desktop"];
        let shown = |id: &str| installed.contains(&id);
        let recent = ids(&["c.desktop", "gone.desktop", "a.desktop", "c.desktop", "b.desktop", "d.desktop"]);
        assert_eq!(recent_row(&recent, shown, 8), ids(&["c.desktop", "a.desktop", "b.desktop", "d.desktop"]), "latest first, removed apps skipped, each once");
        assert_eq!(recent_row(&recent, shown, 3), ids(&["c.desktop", "a.desktop", "b.desktop"]), "one row's worth");
        assert!(recent_row(&[], shown, 8).is_empty());
        assert!(recent_row(&ids(&["gone.desktop"]), shown, 8).is_empty(), "nothing installed: no row");
    }

    /// With the "Recent" row the first page holds a row less; every item
    /// is on exactly one page, in order.
    #[test]
    fn pages_with_the_recent_row() {
        let all: Vec<(String, String)> = (0..23).map(|i| (format!("{i:02}.desktop"), format!("App {i:02}"))).collect();
        let (cols, rows) = (4, 3);
        let with_row = PerPage { first: cols * (rows - 1), rest: cols * rows };
        let pages = arrange(&Vec::new(), &all, with_row, Order::Alphabetical);
        assert_eq!(pages.iter().map(Vec::len).collect::<Vec<_>>(), [8, 12, 3]);
        let flat: Vec<&String> = pages.iter().flatten().collect();
        assert_eq!(flat, all.iter().map(|(id, _)| id).collect::<Vec<_>>(), "each app once, in order");
        let without = arrange(&Vec::new(), &all, cols * rows, Order::Alphabetical);
        assert_eq!(without.iter().map(Vec::len).collect::<Vec<_>>(), [12, 11]);
        // A saved full first page spills its last row into the next.
        let saved = without.clone();
        let spilled = arrange(&saved, &all, with_row, Order::Custom);
        assert_eq!(spilled[0], saved[0][..8]);
        assert_eq!(spilled[1][..4], saved[0][8..]);
        assert_eq!(spilled.iter().flatten().count(), 23);
        // Moving onto the first page keeps it to its size.
        let moved = move_item(&pages, "22.desktop", 0, 0, with_row);
        assert_eq!(moved[0].len(), 8);
        assert_eq!(moved[0][0], "22.desktop");
        assert_eq!(moved.iter().flatten().count(), 23);
        assert_eq!(PerPage { first: 0, rest: 5 }.of(0), 1, "a page holds at least one");
    }
}
