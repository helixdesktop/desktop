//! Switching input sources (helixdesktop/spec
//! `contracts/gsettings/input-settings.md`): the shell binds the
//! `switch-input-source` keys, lists the sources most recently used first,
//! and moves the chosen one to the front of `mru-sources`; the compositor
//! follows that setting.

use std::collections::HashMap;

use gio::prelude::*;

const INPUT_SOURCES: &str = "org.gnome.desktop.input-sources";
const KEYBINDINGS: &str = "org.gnome.desktop.wm.keybindings";

pub type Source = (String, String);

/// The configured sources, most recently used first: the `mru-sources`
/// entries that are in `sources`, then the others in `sources` order.
pub fn mru_order(sources: &[Source], mru: &[Source]) -> Vec<Source> {
    let mut out: Vec<Source> = Vec::new();
    for s in mru.iter().chain(sources) {
        if sources.contains(s) && !out.contains(s) {
            out.push(s.clone());
        }
    }
    out
}

/// `mru-sources` with `chosen` in front.
pub fn with_front(mru: &[Source], chosen: &Source) -> Vec<Source> {
    let mut out = vec![chosen.clone()];
    out.extend(mru.iter().filter(|m| *m != chosen).cloned());
    out
}

fn settings(schema: &str) -> Option<helix_settings::Settings> {
    helix_settings::has_schema(schema).then(|| helix_settings::Settings::new(schema))
}

/// The XKB rules listing layouts and variants with their descriptions.
fn rules_path() -> std::path::PathBuf {
    let root = std::env::var_os("XKB_CONFIG_ROOT").map(std::path::PathBuf::from).unwrap_or_else(|| "/usr/share/X11/xkb".into());
    root.join("rules/evdev.xml")
}

fn unescape(text: &str) -> String {
    text.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&")
}

/// Layout descriptions from an `evdev.xml`: id (`layout` or
/// `layout+variant`) → description.
pub fn parse_descriptions(xml: &str) -> HashMap<String, String> {
    parse_field(xml, "description")
}

/// Short descriptions (`en`, `de`) from an `evdev.xml`, by id.
pub fn parse_short_descriptions(xml: &str) -> HashMap<String, String> {
    parse_field(xml, "shortDescription")
}

/// One `configItem` field of every layout and variant, by id.
fn parse_field(xml: &str, wanted: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut stack: Vec<String> = Vec::new();
    let (mut layout, mut variant) = (String::new(), String::new());
    let mut rest = xml;
    while let Some(start) = rest.find('<') {
        let text = rest[..start].trim();
        if !text.is_empty() && stack.len() >= 3 {
            let n = stack.len();
            let (owner, item, field) = (&stack[n - 3], &stack[n - 2], &stack[n - 1]);
            if item == "configItem" && (owner == "layout" || owner == "variant") {
                let value = unescape(text);
                match (owner.as_str(), field.as_str()) {
                    ("layout", "name") => layout = value,
                    ("variant", "name") => variant = value,
                    ("layout", f) if f == wanted && !layout.is_empty() => {
                        out.insert(layout.clone(), value);
                    }
                    ("variant", f) if f == wanted && !layout.is_empty() && !variant.is_empty() => {
                        out.insert(format!("{layout}+{variant}"), value);
                    }
                    _ => {}
                }
            }
        }
        rest = &rest[start..];
        if let Some(after) = rest.strip_prefix("<!--") {
            rest = after.find("-->").map_or("", |end| &after[end + 3..]);
            continue;
        }
        let Some(end) = rest.find('>') else { break };
        let tag = &rest[1..end];
        rest = &rest[end + 1..];
        if tag.starts_with('?') || tag.starts_with('!') || tag.ends_with('/') {
            continue;
        }
        if let Some(name) = tag.strip_prefix('/') {
            if stack.last().map(String::as_str) == Some(name.trim()) {
                stack.pop();
            }
            if name.trim() == "layout" {
                layout.clear();
            }
            if name.trim() == "variant" {
                variant.clear();
            }
        } else {
            stack.push(tag.split_whitespace().next().unwrap_or("").to_owned());
        }
    }
    out
}

/// The description of a layout id, from the system's XKB rules.
pub fn description(id: &str) -> Option<String> {
    static DESCRIPTIONS: std::sync::OnceLock<HashMap<String, String>> = std::sync::OnceLock::new();
    DESCRIPTIONS
        .get_or_init(|| std::fs::read_to_string(rules_path()).map(|xml| parse_descriptions(&xml)).unwrap_or_default())
        .get(id)
        .cloned()
}

/// The short name the panel shows for a source.
pub fn short_label(source: &Source) -> String {
    static SHORTS: std::sync::OnceLock<HashMap<String, String>> = std::sync::OnceLock::new();
    let shorts = SHORTS.get_or_init(|| std::fs::read_to_string(rules_path()).map(|xml| parse_short_descriptions(&xml)).unwrap_or_default());
    short_label_from(source, shorts)
}

/// [`short_label`] with the rules' short descriptions given.
pub fn short_label_from(source: &Source, shorts: &HashMap<String, String>) -> String {
    let (kind, id) = (source.0.as_str(), source.1.as_str());
    if kind == "ibus" {
        let head = id.split([':', '-']).next().unwrap_or(id);
        return head.chars().take(3).collect();
    }
    let layout = id.split('+').next().unwrap_or(id);
    shorts.get(id).or_else(|| shorts.get(layout)).cloned().unwrap_or_else(|| layout.to_owned())
}

/// `per-window`: each window keeps its own source.
pub fn per_window() -> bool {
    gio::SettingsSchemaSource::default()
        .and_then(|s| s.lookup(INPUT_SOURCES, true))
        .filter(|s| s.has_key("per-window"))
        .is_some_and(|_| helix_settings::Settings::new(INPUT_SOURCES).boolean("per-window"))
}

/// The active source.
pub fn active() -> Option<Source> {
    current().into_iter().next()
}

/// What to do when window focus changes, with `per-window`: the source to
/// activate (if the window has one that is not active), and what to
/// remember for the window.
pub fn on_focus(remembered: Option<&Source>, active: Option<&Source>) -> (Option<Source>, Option<Source>) {
    match (remembered, active) {
        (Some(r), Some(a)) if r == a => (None, None),
        (Some(r), _) => (Some(r.clone()), None),
        (None, Some(a)) => (None, Some(a.clone())),
        (None, None) => (None, None),
    }
}

/// The sources, most recently used first.
pub fn current() -> Vec<Source> {
    let Some(settings) = settings(INPUT_SOURCES) else { return Vec::new() };
    let read = |key: &str| settings.value(key).get::<Vec<Source>>().unwrap_or_default();
    mru_order(&read("sources"), &read("mru-sources"))
}

/// Make `chosen` the active source.
pub fn activate(chosen: &Source) {
    let Some(settings) = settings(INPUT_SOURCES) else { return };
    let mru = settings.value("mru-sources").get::<Vec<Source>>().unwrap_or_default();
    if let Err(err) = settings.set_value("mru-sources", &with_front(&mru, chosen).to_variant()) {
        tracing::warn!(%err, "cannot switch input source");
        return;
    }
    crate::gsettings::sync();
    tracing::info!(source = %chosen.1, "input source switched");
}

/// The configured switch keys: (accelerator, backward).
pub fn accelerators() -> Vec<(String, bool)> {
    let Some(settings) = settings(KEYBINDINGS) else { return Vec::new() };
    let mut out = Vec::new();
    for (key, backward) in [("switch-input-source", false), ("switch-input-source-backward", true)] {
        out.extend(settings.strv(key).iter().map(|a| (a.to_string(), backward)));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_labels() {
        let xml = r#"<xkbConfigRegistry><layoutList>
          <layout><configItem><name>us</name><shortDescription>en</shortDescription><description>English (US)</description></configItem>
            <variantList><variant><configItem><name>dvorak</name><description>English (Dvorak)</description></configItem></variant></variantList></layout>
          <layout><configItem><name>de</name><shortDescription>de</shortDescription><description>German</description></configItem>
            <variantList><variant><configItem><name>neo</name><shortDescription>neo</shortDescription><description>German (Neo 2)</description></configItem></variant></variantList></layout>
        </layoutList></xkbConfigRegistry>"#;
        let shorts = parse_short_descriptions(xml);
        let s = |k: &str, id: &str| short_label_from(&(k.to_owned(), id.to_owned()), &shorts);
        assert_eq!(s("xkb", "us"), "en");
        assert_eq!(s("xkb", "us+dvorak"), "en", "the layout's when the variant has none");
        assert_eq!(s("xkb", "de+neo"), "neo");
        assert_eq!(s("xkb", "fr"), "fr");
        assert_eq!(s("ibus", "anthy"), "ant");
        assert_eq!(s("ibus", "xkb:us::eng"), "xkb");
        assert_eq!(parse_descriptions(xml).get("us+dvorak").map(String::as_str), Some("English (Dvorak)"));
    }

    fn s(id: &str) -> Source {
        ("xkb".into(), id.into())
    }

    #[test]
    fn layout_descriptions() {
        let xml = r#"<?xml version="1.0"?>
<!DOCTYPE xkbConfigRegistry SYSTEM "xkb.dtd">
<xkbConfigRegistry version="1.1">
  <modelList><model><configItem><name>pc105</name><description>Generic 105-key PC</description></configItem></model></modelList>
  <layoutList>
    <layout>
      <configItem>
        <name>de</name>
        <!-- Keyboard indicator -->
        <shortDescription>de</shortDescription>
        <description>German</description>
      </configItem>
      <variantList>
        <variant>
          <configItem>
            <name>nodeadkeys</name>
            <description>German (no dead keys)</description>
          </configItem>
        </variant>
      </variantList>
    </layout>
    <layout>
      <configItem><name>us</name><description>English (US)</description></configItem>
      <variantList><variant><configItem><name>dvorak</name><description>English (Dvorak) &amp; more</description></configItem></variant></variantList>
    </layout>
  </layoutList>
</xkbConfigRegistry>"#;
        let d = parse_descriptions(xml);
        assert_eq!(d.get("de").map(String::as_str), Some("German"));
        assert_eq!(d.get("de+nodeadkeys").map(String::as_str), Some("German (no dead keys)"));
        assert_eq!(d.get("us+dvorak").map(String::as_str), Some("English (Dvorak) & more"));
        assert!(!d.contains_key("pc105"), "models are not layouts");
        // The real file, when installed.
        if rules_path().exists() {
            assert_eq!(description("us").as_deref(), Some("English (US)"));
        }
    }

    #[test]
    fn per_window_focus() {
        let (us, de) = (s("us"), s("de"));
        assert_eq!(on_focus(None, Some(&us)), (None, Some(us.clone())), "first focus: remember the active one");
        assert_eq!(on_focus(Some(&de), Some(&us)), (Some(de.clone()), None), "switch back to its own");
        assert_eq!(on_focus(Some(&us), Some(&us)), (None, None));
    }

    #[test]
    fn most_recently_used_first() {
        let sources = [s("us"), s("de"), s("fr")];
        assert_eq!(mru_order(&[], &[s("us")]), Vec::<Source>::new());
        assert_eq!(mru_order(&sources, &[]), sources, "never used: sources order");
        assert_eq!(mru_order(&sources, &[s("gone"), s("fr"), s("us")]), [s("fr"), s("us"), s("de")]);
        assert_eq!(with_front(&[s("fr"), s("us")], &s("us")), [s("us"), s("fr")]);
        assert_eq!(with_front(&[s("fr")], &s("de")), [s("de"), s("fr")]);
    }
}
