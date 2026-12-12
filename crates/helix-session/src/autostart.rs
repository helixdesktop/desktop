//! Autostart (helixdesktop/spec `org.gnome.SessionManager.md`,
//! "Autostart"): apps from the XDG autostart directories, with GNOME's
//! `AutostartCondition`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::process::{Child, Command};

/// When an entry runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Condition {
    Always,
    /// While a boolean GSettings key is true.
    GSettings { schema: String, key: String },
    /// Only if (or unless) a file under `$XDG_CONFIG_HOME` exists.
    IfExists(String),
    UnlessExists(String),
    /// A form Helix does not know.
    Unknown(String),
}

/// A parsed autostart file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The file name (identifies the entry across directories).
    pub id: String,
    pub path: PathBuf,
    pub exec: Vec<String>,
    pub try_exec: Option<String>,
    pub hidden: bool,
    pub enabled: bool,
    pub only_show_in: Vec<String>,
    pub not_show_in: Vec<String>,
    pub condition: Condition,
    /// `X-GNOME-Autostart-Phase` before `Applications` (started first).
    pub early: bool,
    /// `X-GNOME-Autostart-Delay`.
    pub delay: Duration,
    /// `X-GNOME-AutoRestart`.
    pub auto_restart: bool,
}

/// Phases that come before `Applications` (an unknown phase counts as
/// `Applications`).
const EARLY_PHASES: [&str; 7] = ["EarlyInitialization", "PreDisplayServer", "DisplayServer", "Initialization", "WindowManager", "Panel", "Desktop"];
/// How long the early phase gets before the other apps start.
pub const PHASE_GAP: Duration = Duration::from_secs(1);
/// Restarts allowed within [`RESTART_WINDOW`], and the wait before one.
const RESTARTS: usize = 5;
const RESTART_WINDOW: Duration = Duration::from_secs(60);
const RESTART_WAIT: Duration = Duration::from_secs(1);

/// The `[Desktop Entry]` group's keys (unlocalized).
fn desktop_entry(text: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut in_group = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_group = line == "[Desktop Entry]";
            continue;
        }
        if !in_group || line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let k = k.trim();
            if !k.contains('[') {
                out.entry(k.to_owned()).or_insert_with(|| unescape(v.trim()));
            }
        }
    }
    out
}

/// A string value's escapes (`\s`, `\n`, `\t`, `\r`, `\\`) undone, as
/// GLib's key files do; any other backslash is kept as it is.
fn unescape(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    let mut chars = v.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('s') => out.push(' '),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

/// Split `Exec` into arguments and drop field codes. Quoting is read as
/// GLib's `g_shell_parse_argv` reads it (which GNOME uses for `Exec`),
/// a superset of the Desktop Entry spec's: double quotes, where `\`
/// escapes only `"`, `` ` ``, `$`, `\` and a newline; single quotes, taken
/// literally; and outside quotes a `\` escaping the next character.
/// Ubuntu's own entries rely on the single quotes (`sh -c '…'`,
/// helixdesktop/desktop#347).
pub fn exec_args(exec: &str) -> Vec<String> {
    #[derive(PartialEq)]
    enum Quote {
        None,
        Single,
        Double,
    }
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut quote = Quote::None;
    let mut started = false;
    let mut chars = exec.chars().peekable();
    while let Some(c) = chars.next() {
        match quote {
            Quote::Single => match c {
                '\'' => quote = Quote::None,
                _ => cur.push(c),
            },
            Quote::Double => match c {
                '"' => quote = Quote::None,
                '\\' => match chars.peek() {
                    Some('"' | '`' | '$' | '\\') => cur.push(chars.next().unwrap_or_default()),
                    Some('\n') => {
                        chars.next();
                    }
                    _ => cur.push('\\'),
                },
                _ => cur.push(c),
            },
            Quote::None => match c {
                '"' => {
                    quote = Quote::Double;
                    started = true;
                }
                '\'' => {
                    quote = Quote::Single;
                    started = true;
                }
                '\\' => {
                    match chars.next() {
                        Some('\n') | None => {}
                        Some(n) => cur.push(n),
                    }
                    started = true;
                }
                ' ' | '\t' | '\n' => {
                    if started {
                        args.push(std::mem::take(&mut cur));
                        started = false;
                    }
                }
                _ => {
                    cur.push(c);
                    started = true;
                }
            },
        }
    }
    if started {
        args.push(cur);
    }
    args.into_iter()
        .filter(|a| !(a.len() == 2 && a.starts_with('%') && a != "%%"))
        .map(|a| a.replace("%%", "%"))
        .collect()
}

fn list(value: Option<&String>) -> Vec<String> {
    value.map(|v| v.split(';').filter(|s| !s.is_empty()).map(str::to_owned).collect()).unwrap_or_default()
}

fn condition(value: Option<&String>) -> Condition {
    let Some(value) = value.map(|v| v.trim()).filter(|v| !v.is_empty()) else { return Condition::Always };
    let words: Vec<&str> = value.split_whitespace().collect();
    match words.as_slice() {
        ["GSettings", schema, key] => Condition::GSettings { schema: (*schema).to_owned(), key: (*key).to_owned() },
        ["if-exists", file] => Condition::IfExists((*file).to_owned()),
        ["unless-exists", file] => Condition::UnlessExists((*file).to_owned()),
        _ => Condition::Unknown(value.to_owned()),
    }
}

/// Parse an autostart file.
pub fn parse(id: &str, path: &Path, text: &str) -> Option<Entry> {
    let keys = desktop_entry(text);
    if keys.get("Type").map(String::as_str) != Some("Application") {
        return None;
    }
    let exec = exec_args(keys.get("Exec")?);
    if exec.is_empty() {
        return None;
    }
    let truthy = |k: &str| keys.get(k).is_some_and(|v| v == "true");
    Some(Entry {
        id: id.to_owned(),
        path: path.to_path_buf(),
        exec,
        try_exec: keys.get("TryExec").cloned(),
        hidden: truthy("Hidden"),
        enabled: keys.get("X-GNOME-Autostart-enabled").is_none_or(|v| v != "false"),
        only_show_in: list(keys.get("OnlyShowIn")),
        not_show_in: list(keys.get("NotShowIn")),
        condition: condition(keys.get("AutostartCondition")),
        early: keys.get("X-GNOME-Autostart-Phase").is_some_and(|p| EARLY_PHASES.contains(&p.as_str())),
        delay: Duration::from_secs(keys.get("X-GNOME-Autostart-Delay").and_then(|d| d.trim().parse::<u64>().ok()).unwrap_or(0).min(3600)),
        auto_restart: truthy("X-GNOME-AutoRestart"),
    })
}

/// The autostart directories, most important first.
pub fn directories() -> Vec<PathBuf> {
    let home = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")));
    let dirs = std::env::var("XDG_CONFIG_DIRS").ok().filter(|d| !d.is_empty()).unwrap_or_else(|| "/etc/xdg".into());
    home.into_iter().chain(dirs.split(':').filter(|d| !d.is_empty()).map(PathBuf::from)).map(|d| d.join("autostart")).collect()
}

/// Every entry, earlier directories hiding later files of the same name.
pub fn entries(dirs: &[PathBuf]) -> Vec<Entry> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for dir in dirs {
        let Ok(read) = std::fs::read_dir(dir) else { continue };
        let mut files: Vec<PathBuf> = read.filter_map(|e| e.ok().map(|e| e.path())).filter(|p| p.extension().is_some_and(|x| x == "desktop")).collect();
        files.sort();
        for path in files {
            let id = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            if !seen.insert(id.clone()) {
                continue;
            }
            match std::fs::read_to_string(&path).ok().and_then(|text| parse(&id, &path, &text)) {
                Some(entry) => out.push(entry),
                None => tracing::debug!(path = %path.display(), "not an autostart application"),
            }
        }
    }
    out
}

fn in_path(program: &str, path_var: &str) -> bool {
    if program.contains('/') {
        return Path::new(program).is_file();
    }
    path_var.split(':').filter(|d| !d.is_empty()).any(|d| Path::new(d).join(program).is_file())
}

impl Entry {
    /// Whether the entry applies at all (ignoring a GSettings condition's
    /// current value): `desktops` from `XDG_CURRENT_DESKTOP`.
    pub fn applies(&self, desktops: &[&str], path_var: &str, config_home: &Path) -> bool {
        if self.hidden || !self.enabled {
            return false;
        }
        if !self.only_show_in.is_empty() && !self.only_show_in.iter().any(|d| desktops.contains(&d.as_str())) {
            return false;
        }
        if self.not_show_in.iter().any(|d| desktops.contains(&d.as_str())) {
            return false;
        }
        if self.try_exec.as_ref().is_some_and(|t| !in_path(t, path_var)) {
            return false;
        }
        match &self.condition {
            Condition::Always | Condition::GSettings { .. } => true,
            Condition::IfExists(f) => config_home.join(f).exists(),
            Condition::UnlessExists(f) => !config_home.join(f).exists(),
            Condition::Unknown(c) => {
                tracing::info!(id = self.id, condition = c, "unsupported autostart condition; not starting");
                false
            }
        }
    }
}

/// A GSettings condition's value now (false without the schema or key).
fn gsettings_true(schema: &str, key: &str) -> bool {
    use gio::prelude::*;
    let Some(source) = gio::SettingsSchemaSource::default() else { return false };
    let Some(found) = source.lookup(schema, true) else { return false };
    if !found.has_key(key) || found.key(key).value_type() != *gio::glib::VariantTy::BOOLEAN {
        return false;
    }
    gio::Settings::new(schema).boolean(key)
}

/// When an entry starts, counted from the start of autostart: the early
/// phase at once, the others after [`PHASE_GAP`] when there are early
/// entries; then its delay.
pub fn start_offset(entry: &Entry, any_early: bool) -> Duration {
    let phase = if entry.early || !any_early { Duration::ZERO } else { PHASE_GAP };
    phase + entry.delay
}

/// Whether an app that exited with `status` is started again (with
/// `X-GNOME-AutoRestart`): after a failure (non-zero status or a signal),
/// unless it was restarted [`RESTARTS`] times within [`RESTART_WINDOW`].
pub fn should_restart(status: &std::process::ExitStatus, recent: &[std::time::Instant], now: std::time::Instant) -> bool {
    !status.success() && recent.iter().filter(|t| now.duration_since(**t) < RESTART_WINDOW).count() < RESTARTS
}

/// Runs the session's autostart apps.
pub struct Autostart {
    entries: Vec<Entry>,
    env: BTreeMap<String, String>,
    /// Followed children (conditional and restarted apps).
    running: HashMap<String, Child>,
    /// When each entry may start (start offsets, restart waits).
    due: HashMap<String, std::time::Instant>,
    /// Entries started once and not followed.
    started: HashSet<String>,
    /// Restart times, by entry.
    restarts: HashMap<String, Vec<std::time::Instant>>,
    /// Stopped by a condition: not restarted for exiting.
    stopped: HashSet<String>,
}

impl Autostart {
    /// The entries that apply, to run with `env` added.
    pub fn new(env: BTreeMap<String, String>) -> Self {
        let desktops_var = env.get("XDG_CURRENT_DESKTOP").cloned().or_else(|| std::env::var("XDG_CURRENT_DESKTOP").ok()).unwrap_or_default();
        let desktops: Vec<&str> = desktops_var.split(':').filter(|d| !d.is_empty()).collect();
        let path_var = env.get("PATH").cloned().or_else(|| std::env::var("PATH").ok()).unwrap_or_default();
        let config_home = directories().first().and_then(|d| d.parent().map(Path::to_path_buf)).unwrap_or_default();
        let entries = entries(&directories()).into_iter().filter(|e| e.applies(&desktops, &path_var, &config_home)).collect();
        Self::with_entries(entries, env)
    }

    /// Autostart for `entries` as they are.
    pub fn with_entries(entries: Vec<Entry>, env: BTreeMap<String, String>) -> Self {
        let now = std::time::Instant::now();
        let any_early = entries.iter().any(|e: &Entry| e.early);
        let due = entries.iter().map(|e| (e.id.clone(), now + start_offset(e, any_early))).collect();
        Self { entries, env, running: HashMap::new(), due, started: HashSet::new(), restarts: HashMap::new(), stopped: HashSet::new() }
    }

    /// The GSettings schemas conditions depend on.
    pub fn schemas(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .entries
            .iter()
            .filter_map(|e| match &e.condition {
                Condition::GSettings { schema, .. } => Some(schema.clone()),
                _ => None,
            })
            .collect();
        out.sort();
        out.dedup();
        out
    }

    /// Start what is due and should run; stop conditional apps whose
    /// condition no longer holds; schedule restarts of apps that failed.
    pub fn update(&mut self) {
        let now = std::time::Instant::now();
        // Followed apps that exited.
        let exited: Vec<(String, std::process::ExitStatus)> = self.running.iter_mut().filter_map(|(id, child)| child.try_wait().ok().flatten().map(|s| (id.clone(), s))).collect();
        for (id, status) in exited {
            self.running.remove(&id);
            let restart = self.entries.iter().any(|e| e.id == id && e.auto_restart) && !self.stopped.contains(&id);
            let recent = self.restarts.entry(id.clone()).or_default();
            if restart && should_restart(&status, recent, now) {
                tracing::info!(id, ?status, "autostarted app exited; restarting");
                recent.push(now + RESTART_WAIT);
                self.due.insert(id.clone(), now + RESTART_WAIT);
                self.started.remove(&id);
            } else {
                if !restart {
                    tracing::debug!(id, ?status, "autostarted app ended");
                } else if status.success() {
                    // Often: what it starts was already running.
                    tracing::info!(id, "autostarted app ended cleanly; not restarting");
                } else {
                    tracing::warn!(id, ?status, "autostarted app keeps failing; not restarting");
                }
                // Done: not started again (a conditional app starts again
                // once its condition has gone and come back).
                self.started.insert(id);
            }
        }
        for entry in &self.entries {
            let wanted = match &entry.condition {
                Condition::GSettings { schema, key } => gsettings_true(schema, key),
                _ => true,
            };
            let conditional = matches!(entry.condition, Condition::GSettings { .. });
            let due = self.due.get(&entry.id).is_none_or(|d| *d <= now);
            let running = self.running.contains_key(&entry.id);
            if wanted && due && !running && !self.started.contains(&entry.id) {
                let spawned = Command::new(&entry.exec[0]).args(&entry.exec[1..]).envs(&self.env).spawn();
                match spawned {
                    Ok(child) => {
                        tracing::info!(id = entry.id, pid = child.id(), "autostarted");
                        self.stopped.remove(&entry.id);
                        if conditional || entry.auto_restart {
                            self.running.insert(entry.id.clone(), child);
                        } else {
                            // Started once and not followed.
                            self.started.insert(entry.id.clone());
                        }
                    }
                    Err(err) => {
                        tracing::warn!(id = entry.id, %err, "cannot autostart");
                        self.started.insert(entry.id.clone());
                    }
                }
            } else if !wanted && conditional && !running && self.started.remove(&entry.id) {
                // It ended by itself; it may start when the condition holds again.
            } else if !wanted && running {
                if let Some(pid) = self.running.get(&entry.id).and_then(|c| c.id()) {
                    tracing::info!(id = entry.id, pid, "condition no longer holds; stopping");
                    // SAFETY: kill(2) on our own child.
                    unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
                }
                self.stopped.insert(entry.id.clone());
                self.running.remove(&entry.id);
            }
        }
    }

    /// Whether anything is still to start or to follow.
    fn busy(&self) -> bool {
        !self.running.is_empty() || self.entries.iter().any(|e| !self.started.contains(&e.id) && !self.running.contains_key(&e.id) && !matches!(e.condition, Condition::GSettings { .. }))
    }

    /// Run, following phases, delays, restarts and GSettings conditions,
    /// until `stop` resolves.
    pub async fn run(mut self, stop: impl std::future::Future<Output = ()>) {
        self.update();
        let schemas = self.schemas();
        let names: Vec<&str> = schemas.iter().map(String::as_str).filter(|s| helix_settings::has_schema(s)).collect();
        let settings = helix_settings::GSettings::new(&names);
        let (mut changes, _watch) = settings.watch();
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        tokio::pin!(stop);
        loop {
            if !self.busy() && schemas.is_empty() {
                break;
            }
            tokio::select! {
                _ = &mut stop => break,
                change = changes.recv(), if !schemas.is_empty() => {
                    if change.is_none() {
                        break;
                    }
                    self.update();
                }
                _ = tick.tick() => self.update(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exec_lines() {
        assert_eq!(exec_args("orca"), ["orca"]);
        assert_eq!(exec_args("app --flag %U"), ["app", "--flag"]);
        assert_eq!(exec_args(r#""/opt/my app/run" "a \"b\"" 100%%"#), ["/opt/my app/run", "a \"b\"", "100%"]);
        // Single quotes and backslashes as GLib reads them (#347).
        assert_eq!(exec_args("  sh  -c  'x' "), ["sh", "-c", "x"]);
        assert_eq!(exec_args(r#"a 'it''s' "\q\$\`\"" b\ c '' "" x"#), ["a", "its", r#"\q$`""#, "b c", "", "", "x"]);
        assert_eq!(exec_args(r#"sh -c 'echo "$HOME" \'"#), ["sh", "-c", r#"echo "$HOME" \"#]);
        // Ubuntu's own entries.
        assert_eq!(exec_args("sh -c '/usr/bin/nvidia-settings --load-config-only'"), ["sh", "-c", "/usr/bin/nvidia-settings --load-config-only"]);
        assert_eq!(
            exec_args(r#"sh -c 'if [ -e "$HOME/.config/upgrade-need-font-restore" ]; then gsettings set org.gnome.desktop.interface font-name "Noto Sans 9";rm -f "$HOME/.config/upgrade-need-font-restore"; fi'"#),
            ["sh", "-c", r#"if [ -e "$HOME/.config/upgrade-need-font-restore" ]; then gsettings set org.gnome.desktop.interface font-name "Noto Sans 9";rm -f "$HOME/.config/upgrade-need-font-restore"; fi"#]
        );
        // Key-file escapes come off before the Exec quoting is read.
        let e = parse("e.desktop", Path::new("/x"), "[Desktop Entry]\nType=Application\nExec=say \"a\\\\$b\"\\s\"c\\\\\\\\d\"\n").unwrap();
        assert_eq!(e.exec, ["say", "a$b", "c\\d"]);
    }

    #[test]
    fn parsing_and_rules() {
        let text = "[Desktop Entry]\nType=Application\nName=Orca\nName[de]=Orka\nExec=orca\nAutostartCondition=GSettings org.gnome.desktop.a11y.applications screen-reader-enabled\nOnlyShowIn=GNOME;Unity;\n[Desktop Action x]\nExec=other\n";
        let e = parse("orca-autostart.desktop", Path::new("/x"), text).unwrap();
        assert_eq!(e.exec, ["orca"]);
        assert_eq!(e.condition, Condition::GSettings { schema: "org.gnome.desktop.a11y.applications".into(), key: "screen-reader-enabled".into() });
        let home = Path::new("/nonexistent");
        assert!(e.applies(&["Helix", "GNOME"], "", home));
        assert!(!e.applies(&["XFCE"], "", home));
        let hidden = parse("h.desktop", Path::new("/x"), "[Desktop Entry]\nType=Application\nExec=a\nHidden=true\n").unwrap();
        assert!(!hidden.applies(&[], "", home));
        let off = parse("o.desktop", Path::new("/x"), "[Desktop Entry]\nType=Application\nExec=a\nX-GNOME-Autostart-enabled=false\n").unwrap();
        assert!(!off.applies(&[], "", home));
        let not = parse("n.desktop", Path::new("/x"), "[Desktop Entry]\nType=Application\nExec=a\nNotShowIn=GNOME;\n").unwrap();
        assert!(!not.applies(&["Helix", "GNOME"], "", home));
        let try_exec = parse("t.desktop", Path::new("/x"), "[Desktop Entry]\nType=Application\nExec=a\nTryExec=no-such-program-here\n").unwrap();
        assert!(!try_exec.applies(&[], "/usr/bin:/bin", home));
        let sh = parse("s.desktop", Path::new("/x"), "[Desktop Entry]\nType=Application\nExec=a\nTryExec=sh\n").unwrap();
        assert!(sh.applies(&[], "/usr/bin:/bin", home));
        let odd = parse("u.desktop", Path::new("/x"), "[Desktop Entry]\nType=Application\nExec=a\nAutostartCondition=GNOME3 if-session gnome\n").unwrap();
        assert!(!odd.applies(&[], "", home));
        assert!(parse("l.desktop", Path::new("/x"), "[Desktop Entry]\nType=Link\nURL=x\n").is_none());
    }

    #[test]
    fn phases_delays_restarts() {
        let e = |extra: &str| parse("p.desktop", Path::new("/x"), &format!("[Desktop Entry]\nType=Application\nExec=a\n{extra}")).unwrap();
        let panel = e("X-GNOME-Autostart-Phase=Panel\n");
        let app = e("X-GNOME-Autostart-Delay=5\n");
        let odd = e("X-GNOME-Autostart-Phase=Whenever\nX-GNOME-AutoRestart=true\n");
        assert!(panel.early && !app.early && !odd.early && odd.auto_restart);
        assert_eq!(start_offset(&panel, true), Duration::ZERO);
        assert_eq!(start_offset(&app, true), PHASE_GAP + Duration::from_secs(5));
        assert_eq!(start_offset(&app, false), Duration::from_secs(5), "no early apps: no gap");
        use std::os::unix::process::ExitStatusExt;
        let now = std::time::Instant::now();
        let failed = std::process::ExitStatus::from_raw(1 << 8);
        assert!(should_restart(&failed, &[], now));
        assert!(!should_restart(&std::process::ExitStatus::from_raw(0), &[], now), "a clean exit stays");
        assert!(!should_restart(&failed, &[now; 5], now), "too many");
    }

    #[tokio::test]
    async fn a_failing_app_is_restarted() {
        let dir = std::env::temp_dir().join(format!("helix-restart-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("runs");
        let entry = parse("r.desktop", Path::new("/x"), &format!("[Desktop Entry]\nType=Application\nExec=sh -c \"echo x >> {}; exit 3\"\nX-GNOME-AutoRestart=true\n", log.display())).unwrap();
        let mut a = Autostart::with_entries(vec![entry], BTreeMap::new());
        for _ in 0..40 {
            a.update();
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let runs = std::fs::read_to_string(&log).unwrap_or_default().lines().count();
        assert!((2..=5).contains(&runs), "restarted after failing: {runs} runs");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_app_that_ends_cleanly_is_not_started_again() {
        let dir = std::env::temp_dir().join(format!("helix-clean-exit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("runs");
        let entry = parse("c.desktop", Path::new("/x"), &format!("[Desktop Entry]\nType=Application\nExec=sh -c \"echo x >> {}\"\nX-GNOME-AutoRestart=true\n", log.display())).unwrap();
        let mut a = Autostart::with_entries(vec![entry], BTreeMap::new());
        for _ in 0..15 {
            a.update();
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let runs = std::fs::read_to_string(&log).unwrap_or_default().lines().count();
        assert_eq!(runs, 1, "started once");
        assert!(!a.busy(), "nothing left to follow");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn directories_shadow() {
        let base = std::env::temp_dir().join(format!("helix-autostart-{}", std::process::id()));
        let (a, b) = (base.join("a"), base.join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(a.join("x.desktop"), "[Desktop Entry]\nType=Application\nExec=mine\n").unwrap();
        std::fs::write(b.join("x.desktop"), "[Desktop Entry]\nType=Application\nExec=system\n").unwrap();
        std::fs::write(b.join("y.desktop"), "[Desktop Entry]\nType=Application\nExec=other\n").unwrap();
        let found = entries(&[a, b]);
        assert_eq!(found.iter().map(|e| (e.id.as_str(), e.exec[0].as_str())).collect::<Vec<_>>(), [("x.desktop", "mine"), ("y.desktop", "other")]);
        let config = base.join("cfg");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(config.join("marker"), "").unwrap();
        let e = |c: &str| parse("c.desktop", Path::new("/x"), &format!("[Desktop Entry]\nType=Application\nExec=a\nAutostartCondition={c}\n")).unwrap();
        assert!(e("if-exists marker").applies(&[], "", &config));
        assert!(!e("unless-exists marker").applies(&[], "", &config));
        std::fs::remove_dir_all(&base).unwrap();
    }
}
