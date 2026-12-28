//! App usage (helixdesktop/spec `contracts/gsettings/org.gnome.desktop.privacy.md`,
//! "App usage"): with `remember-app-usage`, launches from the shell are
//! counted, and the launcher's search ranks often and recently used apps
//! first among equal matches. The app grid's "Recent" row shows the apps
//! launched last ([`recent`], kept apart from the counts).
//!
//! The files are read and written only by the [`Store`]'s own thread: the
//! shell's UI thread reads a copy in memory, so a slow or stuck disk
//! delays saving a launch but never the shell (helixdesktop/desktop#353).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex, OnceLock, PoisonError};

const SCHEMA: &str = "org.gnome.desktop.privacy";
/// After this many days, a launch counts half.
const HALF_LIFE_DAYS: f64 = 30.0;

/// Launches by desktop file id: (count, last launch, Unix seconds).
pub type Usage = HashMap<String, (u32, i64)>;

/// The launch counts, in the store's directory.
const USAGE_FILE: &str = "app-usage";
/// The apps launched last, one desktop file id a line, the latest first.
const RECENT_FILE: &str = "recent-apps";

/// How many recent launches are kept: more than the widest grid row
/// (8), so that apps since removed or hidden can be skipped.
pub const RECENT_KEPT: usize = 16;

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// `remember-app-usage` (true without the key).
pub fn enabled() -> bool {
    if !helix_settings::has_schema(SCHEMA) {
        return true;
    }
    let s = helix_settings::Settings::new(SCHEMA);
    !s.settings_schema().is_some_and(|x| x.has_key("remember-app-usage")) || s.boolean("remember-app-usage")
}

/// The file's lines: `<id>\t<count>\t<last>`.
pub fn parse(text: &str) -> Usage {
    text.lines()
        .filter_map(|l| {
            let mut f = l.split('\t');
            let id = f.next()?.to_owned();
            Some((id, (f.next()?.parse().ok()?, f.next()?.parse().ok()?)))
        })
        .collect()
}

fn format(usage: &Usage) -> String {
    let mut lines: Vec<String> = usage.iter().map(|(id, (n, t))| format!("{id}\t{n}\t{t}")).collect();
    lines.sort();
    lines.join("\n") + "\n"
}

/// The usage recorded (none, and the record deleted, when usage is not
/// remembered).
pub fn read() -> Usage {
    if !enabled() {
        store().forget();
        return Usage::new();
    }
    store().usage()
}

/// Count a launch of `id` (and make it the latest recent app).
pub fn record(id: &str) {
    if !enabled() {
        store().forget();
        return;
    }
    store().record(id, now());
}

/// `recent` (the latest first) after a launch of `id`: it moves to the
/// front, once, and at most [`RECENT_KEPT`] are kept.
pub fn push_recent(recent: &[String], id: &str) -> Vec<String> {
    let mut out = vec![id.to_owned()];
    out.extend(recent.iter().filter(|r| *r != id).cloned());
    out.truncate(RECENT_KEPT);
    out
}

/// The recent apps file's lines (blank ones and repeats dropped).
pub fn parse_recent(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for id in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if !out.iter().any(|r| r == id) {
            out.push(id.to_owned());
        }
    }
    out.truncate(RECENT_KEPT);
    out
}

/// The apps launched last, the latest first (none, and the record
/// deleted, when usage is not remembered).
pub fn recent() -> Vec<String> {
    if !enabled() {
        store().forget();
        return Vec::new();
    }
    store().recent()
}

/// Forget the recent apps ("Clear Recent Apps"); the launch counts that
/// rank search results stay.
pub fn clear_recent() {
    store().clear_recent();
}

/// Start loading the record, so that it is in memory by the time the
/// launcher first asks.
pub fn start() {
    store();
}

fn store() -> &'static Store {
    static STORE: OnceLock<Store> = OnceLock::new();
    STORE.get_or_init(|| Store::open(gio::glib::user_data_dir().join("helix")))
}

/// A change to the record.
enum Op {
    Record(String, i64),
    ClearRecent,
    /// Usage is not remembered: drop both and delete the files.
    Forget,
}

#[derive(Clone, Default)]
struct Record {
    usage: Usage,
    recent: Vec<String>,
}

/// What to do with a file: write it out (`true`) or delete it (`false`).
type Change = Option<bool>;

/// Apply `op` to `record`; what it means for the two files (usage, recent).
fn apply(record: &mut Record, op: &Op) -> (Change, Change) {
    match op {
        Op::Record(id, at) => {
            record.recent = push_recent(&record.recent, id);
            let entry = record.usage.entry(id.clone()).or_insert((0, 0));
            entry.0 = entry.0.saturating_add(1);
            entry.1 = *at;
            (Some(true), Some(true))
        }
        Op::ClearRecent => {
            record.recent.clear();
            (None, Some(false))
        }
        Op::Forget => {
            *record = Record::default();
            (Some(false), Some(false))
        }
    }
}

#[derive(Default)]
struct Shared {
    record: Record,
    /// The files have been read; until then changes also wait in
    /// `pending`, to be applied again on top of what the files hold.
    loaded: bool,
    pending: Vec<Op>,
    /// Not yet written: (usage, recent).
    unsaved: (Change, Change),
}

impl Shared {
    fn note(&mut self, (usage, recent): (Change, Change)) {
        self.unsaved.0 = usage.or(self.unsaved.0);
        self.unsaved.1 = recent.or(self.unsaved.1);
    }
}

enum Wake {
    Save,
    /// Answered once everything changed before it is written.
    #[cfg(test)]
    Sync(mpsc::Sender<()>),
}

/// The app usage files in one directory. Changes apply in memory at once;
/// a thread of its own reads the files first and writes them after each
/// change.
pub struct Store {
    wake: mpsc::Sender<Wake>,
    shared: Arc<Mutex<Shared>>,
}

fn lock(shared: &Mutex<Shared>) -> std::sync::MutexGuard<'_, Shared> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Store {
    /// Start the thread, which first loads the files in `dir`; until then
    /// the record holds only the changes made since.
    pub fn open(dir: PathBuf) -> Self {
        let (wake, rx) = mpsc::channel();
        let shared = Arc::new(Mutex::new(Shared::default()));
        let theirs = shared.clone();
        let spawned = std::thread::Builder::new().name("app-usage".into()).spawn(move || run(&dir, &rx, &theirs));
        if let Err(err) = spawned {
            tracing::warn!(%err, "can't start the app usage thread; launches are not saved");
        }
        Self { wake, shared }
    }

    fn change(&self, op: Op) {
        let mut shared = lock(&self.shared);
        let changes = apply(&mut shared.record, &op);
        if shared.loaded {
            shared.note(changes);
        } else {
            shared.pending.push(op);
        }
        drop(shared);
        let _ = self.wake.send(Wake::Save);
    }

    /// Count a launch of `id` at `at` (Unix seconds).
    pub fn record(&self, id: &str, at: i64) {
        self.change(Op::Record(id.to_owned(), at));
    }

    pub fn clear_recent(&self) {
        self.change(Op::ClearRecent);
    }

    pub fn forget(&self) {
        self.change(Op::Forget);
    }

    pub fn usage(&self) -> Usage {
        lock(&self.shared).record.usage.clone()
    }

    pub fn recent(&self) -> Vec<String> {
        lock(&self.shared).record.recent.clone()
    }

    /// Wait until everything changed so far is written.
    #[cfg(test)]
    fn sync(&self) {
        let (tx, rx) = mpsc::channel();
        let _ = self.wake.send(Wake::Sync(tx));
        let _ = rx.recv();
    }
}

fn run(dir: &Path, wake: &mpsc::Receiver<Wake>, shared: &Mutex<Shared>) {
    let load = |name| std::fs::read_to_string(dir.join(name)).unwrap_or_default();
    let mut record = Record { usage: parse(&load(USAGE_FILE)), recent: parse_recent(&load(RECENT_FILE)) };
    {
        let mut shared = lock(shared);
        for op in std::mem::take(&mut shared.pending) {
            let changes = apply(&mut record, &op);
            shared.note(changes);
        }
        shared.record = record;
        shared.loaded = true;
    }
    #[cfg(test)]
    let mut synced = Vec::new();
    loop {
        // One write for everything changed meanwhile: after a stall, the
        // backlog costs one write, not one each.
        let (record, (usage, recent)) = {
            let mut shared = lock(shared);
            (shared.record.clone(), std::mem::take(&mut shared.unsaved))
        };
        save(dir, USAGE_FILE, usage, || format(&record.usage));
        save(dir, RECENT_FILE, recent, || record.recent.join("\n") + "\n");
        #[cfg(test)]
        for done in synced.drain(..) {
            let _: Result<(), _> = mpsc::Sender::send(&done, ());
        }
        let Ok(first) = wake.recv() else { return };
        for w in std::iter::once(first).chain(std::iter::from_fn(|| wake.try_recv().ok())) {
            match w {
                Wake::Save => {}
                #[cfg(test)]
                Wake::Sync(done) => synced.push(done),
            }
        }
    }
}

fn save(dir: &Path, name: &str, change: Change, text: impl FnOnce() -> String) {
    let path = dir.join(name);
    match change {
        None => {}
        Some(false) => {
            let _ = std::fs::remove_file(path);
        }
        Some(true) => {
            let _ = std::fs::create_dir_all(dir);
            // Written whole, then renamed over the old one.
            let tmp = dir.join(format!(".{name}.tmp"));
            if std::fs::write(&tmp, text()).is_ok() {
                let _ = std::fs::rename(&tmp, &path);
            }
        }
    }
}

/// Whether the app grid shows its "Recent" row: `org.helixdesktop.shell
/// app-grid-recent` (true without the key) and `remember-app-usage`.
pub fn recent_row_on() -> bool {
    enabled() && helix_settings::Schema::open(HELIX_SCHEMA).get_or("app-grid-recent", true)
}

const HELIX_SCHEMA: &str = "org.helixdesktop.shell";

/// Tell the shell UI whether the "Recent" row shows, now and whenever
/// `app-grid-recent` or `remember-app-usage` changes.
pub async fn follow_recent_row(ui: tokio::sync::mpsc::UnboundedSender<crate::UiEvent>) {
    let _ = ui.send(crate::UiEvent::RecentApps(recent_row_on()));
    let schemas: Vec<&str> = [HELIX_SCHEMA, SCHEMA].into_iter().filter(|s| helix_settings::has_schema(s)).collect();
    if schemas.is_empty() {
        return;
    }
    let settings = helix_settings::GSettings::new(&schemas);
    let (mut changes, _watch) = settings.watch();
    let mut last = recent_row_on();
    while changes.recv().await.is_some() {
        let on = recent_row_on();
        if on != last {
            tracing::info!(on, "the app grid's recent row setting changed");
            last = on;
            let _ = ui.send(crate::UiEvent::RecentApps(on));
        }
    }
}

/// How much `id` was used: its launches, each halving in weight every
/// [`HALF_LIFE_DAYS`] since the last one.
pub fn score(usage: &Usage, id: &str, at: i64) -> f64 {
    let Some((n, last)) = usage.get(id) else { return 0.0 };
    let days = ((at - last).max(0) as f64) / 86_400.0;
    f64::from(*n) * 0.5f64.powf(days / HALF_LIFE_DAYS)
}

/// Now, for [`score`].
pub fn at() -> i64 {
    now()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scores() {
        let u = parse("a.desktop\t10\t1000000\nb.desktop\t10\t0\nbad line\n");
        assert_eq!(u.len(), 2);
        let at = 1_000_000;
        assert!((score(&u, "a.desktop", at) - 10.0).abs() < 1e-9);
        assert!(score(&u, "b.desktop", at) < 10.0, "older counts less");
        assert_eq!(score(&u, "c.desktop", at), 0.0);
        assert_eq!(parse(&format(&u)), u);
    }

    #[test]
    fn recent_launches() {
        let ids = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let r = push_recent(&[], "a.desktop");
        let r = push_recent(&r, "b.desktop");
        assert_eq!(r, ids(&["b.desktop", "a.desktop"]), "the latest first");
        let r = push_recent(&r, "a.desktop");
        assert_eq!(r, ids(&["a.desktop", "b.desktop"]), "launched again: moved to the front, once");
        let many: Vec<String> = (0..40).map(|i| format!("{i}.desktop")).collect();
        let r = many.iter().fold(Vec::new(), |r, id| push_recent(&r, id));
        assert_eq!(r.len(), RECENT_KEPT);
        assert_eq!(r[0], "39.desktop");
        assert_eq!(parse_recent("b.desktop\n\na.desktop\nb.desktop\n"), ids(&["b.desktop", "a.desktop"]));
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("helix-app-usage-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_store_loads_writes_and_forgets() {
        let dir = scratch("files");
        std::fs::write(dir.join(USAGE_FILE), "a.desktop\t2\t100\n").unwrap();
        std::fs::write(dir.join(RECENT_FILE), "a.desktop\n").unwrap();
        let store = Store::open(dir.clone());
        store.sync();
        assert_eq!(store.usage().get("a.desktop"), Some(&(2, 100)), "loaded");

        store.record("b.desktop", 200);
        store.record("a.desktop", 300);
        store.sync();
        assert_eq!(store.usage().get("a.desktop"), Some(&(3, 300)));
        assert_eq!(store.usage().get("b.desktop"), Some(&(1, 200)));
        assert_eq!(store.recent(), ["a.desktop", "b.desktop"]);
        let read = |name| std::fs::read_to_string(dir.join(name)).ok();
        assert_eq!(read(USAGE_FILE).as_deref(), Some("a.desktop\t3\t300\nb.desktop\t1\t200\n"));
        assert_eq!(read(RECENT_FILE).as_deref(), Some("a.desktop\nb.desktop\n"));

        store.clear_recent();
        store.sync();
        assert!(store.recent().is_empty());
        assert_eq!(read(RECENT_FILE), None, "Clear Recent Apps deletes the file");
        assert!(read(USAGE_FILE).is_some(), "and keeps the counts");

        store.record("c.desktop", 400);
        store.forget();
        store.sync();
        assert!(store.usage().is_empty() && store.recent().is_empty());
        assert_eq!((read(USAGE_FILE), read(RECENT_FILE)), (None, None), "not remembered: both deleted");
        let left: Vec<_> = std::fs::read_dir(&dir).unwrap().collect();
        assert!(left.is_empty(), "no temporary files left: {left:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A disk that doesn't answer (here: FIFOs, whose open waits for the
    /// other end) holds up the store's thread, never its callers
    /// (helixdesktop/desktop#353: the shell froze for 13 s).
    #[test]
    fn a_stuck_disk_does_not_hold_up_callers() {
        let dir = scratch("stuck");
        for name in [USAGE_FILE, RECENT_FILE] {
            let path = std::ffi::CString::new(dir.join(name).into_os_string().into_encoded_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        }
        let (done, finished) = mpsc::channel();
        std::thread::spawn(move || {
            let store = Store::open(dir);
            store.record("a.desktop", 1);
            let _ = (store.usage(), store.recent());
            store.clear_recent();
            store.record("b.desktop", 2);
            store.forget();
            let _ = done.send(());
            // The store's thread stays stuck on the FIFO until the test
            // process ends.
            std::mem::forget(store);
        });
        assert!(
            finished.recv_timeout(std::time::Duration::from_secs(5)).is_ok(),
            "recording or reading waited for the disk"
        );
    }
}
