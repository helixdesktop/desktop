//! Notices when the UI thread is busy too long: while it is, the shell
//! does not read its Wayland socket, and a compositor drops a client whose
//! socket stays full. The UI marks what it is doing with [`scope`]; work
//! that takes over [`SLOW`] is logged (a warning now and then, with its
//! slowest steps), and a thread reports work still running after
//! [`STUCK`] and every [`STUCK_AGAIN`] after that: what runs (outermost
//! first, such as `Wayland events > wl_output.done > dock update`) and
//! whether the thread is computing or waiting (and in which system call),
//! so that a log names the culprit (helixdesktop/desktop#309).

use std::borrow::Cow;
use std::fmt::Write as _;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// One piece of UI work taking longer than this is logged.
pub const SLOW: Duration = Duration::from_millis(50);

/// Work still running after this is reported while it runs.
pub const STUCK: Duration = Duration::from_secs(1);

/// Work still running is reported again this often.
const STUCK_AGAIN: Duration = Duration::from_secs(5);

/// The slowest steps named in a warning.
const STEPS_SHOWN: usize = 3;

/// Warnings at most this often (the rest at debug level).
const WARN_EVERY: Duration = Duration::from_secs(10);

/// Steps shorter than this are not listed in the details.
const STEP: Duration = Duration::from_millis(5);

#[derive(Default)]
struct State {
    /// The thread watched (the UI's), once [`start`] ran.
    thread: Option<std::thread::ThreadId>,
    /// Its kernel thread id (for its state in `/proc`).
    tid: Option<libc::pid_t>,
    /// What runs now, outermost first, and since when.
    stack: Vec<(Cow<'static, str>, Instant)>,
    /// Nested steps of the current outermost work that took a while.
    steps: Vec<(Cow<'static, str>, Duration)>,
    /// The outermost work's start that was reported as stuck, and when
    /// it was last reported.
    stuck_reported: Option<(Instant, Instant)>,
    /// While the outermost work is stuck: what the thread was found doing
    /// at each look, and how often.
    samples: Vec<(String, u32)>,
    limiter: Limiter,
}

static STATE: Mutex<State> = Mutex::new(State {
    thread: None,
    tid: None,
    stack: Vec::new(),
    steps: Vec::new(),
    stuck_reported: None,
    samples: Vec::new(),
    limiter: Limiter { last: None, quiet: 0 },
});

fn state() -> std::sync::MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Watch the calling thread (the UI's) from now on.
pub fn start() {
    {
        let mut s = state();
        s.thread = Some(std::thread::current().id());
        // SAFETY: gettid has no preconditions.
        s.tid = Some(unsafe { libc::gettid() });
    }
    let spawned = std::thread::Builder::new().name("ui-watchdog".into()).spawn(|| loop {
        std::thread::sleep(STUCK / 4);
        let mut s = state();
        let Some((what, since)) = s.stack.first().cloned() else { continue };
        let now = Instant::now();
        if now.duration_since(since) < STUCK {
            continue;
        }
        let doing: Vec<&str> = s.stack.iter().map(|(w, _)| w.as_ref()).collect();
        let doing = doing.join(" > ");
        let thread = s.tid.map_or_else(|| "unknown".to_owned(), thread_state);
        sample(&mut s.samples, format!("{doing} ({thread})"));
        let report = match s.stuck_reported {
            Some((start, last)) if start == since => now.duration_since(last) >= STUCK_AGAIN,
            _ => true,
        };
        if report {
            s.stuck_reported = Some((since, now));
            drop(s);
            tracing::warn!(what = %what, doing, thread, ms = since.elapsed().as_millis() as u64, "UI thread still busy; the shell is not reading its Wayland socket");
        }
    });
    if let Err(err) = spawned {
        tracing::warn!(%err, "cannot start the UI watchdog");
    }
}

/// Whether the calling thread is the UI's (watched since [`start`]):
/// code shared with other threads uses this not to wait on the UI
/// thread.
pub fn on_ui_thread() -> bool {
    state().thread == Some(std::thread::current().id())
}

/// Marks UI work until dropped.
#[must_use]
pub struct Scope {
    active: bool,
}

/// `what` runs on the UI thread until the scope is dropped.
pub fn scope(what: &'static str) -> Scope {
    enter(Cow::Borrowed(what))
}

/// Like [`scope`], for a name made at run time (an object or event).
pub fn scope_owned(what: String) -> Scope {
    enter(Cow::Owned(what))
}

/// Like [`scope`], for a Wayland event: `interface.Variant` (the event's
/// variant as `Debug` prints it, up to its fields).
pub fn wayland_scope(interface: &str, event: &impl std::fmt::Debug) -> Scope {
    let mut name = NameOnly(format!("{interface}."));
    let _ = write!(name, "{event:?}");
    enter(Cow::Owned(name.0))
}

/// Like [`scope`], for a UI event: named by its variant (as `Debug`
/// prints it, up to its fields).
pub fn event_scope(event: &impl std::fmt::Debug) -> Scope {
    let mut name = NameOnly(String::from("event "));
    let _ = write!(name, "{event:?}");
    enter(Cow::Owned(name.0))
}

fn enter(what: Cow<'static, str>) -> Scope {
    let mut s = state();
    if s.thread != Some(std::thread::current().id()) {
        return Scope { active: false };
    }
    s.stack.push((what, Instant::now()));
    Scope { active: true }
}

impl Drop for Scope {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let mut s = state();
        let Some((what, since)) = s.stack.pop() else { return };
        let took = since.elapsed();
        if !s.stack.is_empty() {
            if took >= STEP {
                // Named by its path below the outermost work.
                let mut path: Vec<&str> = s.stack[1..].iter().map(|(w, _)| w.as_ref()).collect();
                path.push(what.as_ref());
                let path = path.join(" > ");
                s.steps.push((Cow::Owned(path), took));
            }
            return;
        }
        let steps = std::mem::take(&mut s.steps);
        let samples = std::mem::take(&mut s.samples);
        if took < SLOW {
            return;
        }
        let warn = s.limiter.warn(Instant::now());
        drop(s);
        let ms = took.as_millis() as u64;
        let details: Vec<String> = steps.iter().map(|(w, d)| format!("{w} {} ms", d.as_millis())).collect();
        let details = details.join(", ");
        let slowest = slowest(&steps);
        let mostly = mostly(&samples);
        match warn {
            Some(quiet) => tracing::warn!(what = %what, ms, slowest, mostly, quiet, "UI thread was busy; the shell did not read its Wayland socket meanwhile"),
            None => tracing::debug!(what = %what, ms, slowest, mostly, "UI thread was busy"),
        }
        if !details.is_empty() {
            tracing::debug!(what = %what, steps = %details, "where the UI thread's time went");
        }
    }
}

/// The [`STEPS_SHOWN`] slowest steps, slowest first (`path ms, …`). A
/// step that took its time in one step inside it (nine tenths or more)
/// is left out for that one, so that the culprit shows, with its path.
fn slowest(steps: &[(Cow<'static, str>, Duration)]) -> String {
    let inside = |outer: &str, inner: &str| inner.len() > outer.len() && inner.starts_with(outer) && inner[outer.len()..].starts_with(" > ");
    let mut sorted: Vec<&(Cow<'static, str>, Duration)> = steps
        .iter()
        .filter(|(outer, took)| !steps.iter().any(|(inner, t)| inside(outer, inner) && t.as_micros() * 10 >= took.as_micros() * 9))
        .collect();
    sorted.sort_by_key(|s| std::cmp::Reverse(s.1));
    let shown: Vec<String> = sorted.iter().take(STEPS_SHOWN).map(|(w, d)| format!("{w} {} ms", d.as_millis())).collect();
    shown.join(", ")
}

/// Count one look at what the thread was doing.
fn sample(samples: &mut Vec<(String, u32)>, seen: String) {
    match samples.iter_mut().find(|(s, _)| *s == seen) {
        Some((_, n)) => *n += 1,
        None => samples.push((seen, 1)),
    }
}

/// What the thread was found doing most often while stuck, with its
/// share of the looks (empty if it never was stuck).
fn mostly(samples: &[(String, u32)]) -> String {
    let total: u32 = samples.iter().map(|(_, n)| n).sum();
    let Some((seen, n)) = samples.iter().max_by_key(|(_, n)| *n) else { return String::new() };
    format!("{seen} {}%", n * 100 / total.max(1))
}

/// Whether thread `tid` of this process is running or waiting, and for
/// what (from `/proc`): `running`, or `waiting in futex (a lock)` and
/// the like.
fn thread_state(tid: libc::pid_t) -> String {
    let dir = format!("/proc/self/task/{tid}");
    let stat = std::fs::read_to_string(format!("{dir}/stat")).unwrap_or_default();
    let syscall = std::fs::read_to_string(format!("{dir}/syscall")).unwrap_or_default();
    let wchan = std::fs::read_to_string(format!("{dir}/wchan")).unwrap_or_default();
    describe_thread(&stat, &syscall, &wchan)
}

/// [`thread_state`] from the contents of the thread's `stat`, `syscall`
/// and `wchan` files.
fn describe_thread(stat: &str, syscall: &str, wchan: &str) -> String {
    // The state follows the command name, which may hold spaces and ')'.
    let state = stat.rsplit_once(')').and_then(|(_, rest)| rest.split_whitespace().next()).unwrap_or("?");
    if state == "R" {
        return "running".to_owned();
    }
    let number = syscall.split_whitespace().next().and_then(|n| n.parse::<libc::c_long>().ok());
    let call = match number {
        Some(libc::SYS_futex) => "futex (a lock)".to_owned(),
        // aarch64 has only the p-variants (no poll or epoll_wait).
        #[cfg(target_arch = "x86_64")]
        Some(libc::SYS_poll) => "poll".to_owned(),
        #[cfg(target_arch = "x86_64")]
        Some(libc::SYS_epoll_wait) => "epoll_wait".to_owned(),
        Some(libc::SYS_ppoll) => "poll".to_owned(),
        Some(libc::SYS_epoll_pwait) => "epoll_wait".to_owned(),
        Some(libc::SYS_read) => "read".to_owned(),
        Some(libc::SYS_write) => "write".to_owned(),
        Some(libc::SYS_recvmsg | libc::SYS_recvfrom) => "recvmsg".to_owned(),
        Some(libc::SYS_sendmsg | libc::SYS_sendto) => "sendmsg".to_owned(),
        Some(libc::SYS_connect) => "connect".to_owned(),
        Some(libc::SYS_openat) => "openat".to_owned(),
        Some(libc::SYS_nanosleep | libc::SYS_clock_nanosleep) => "sleep".to_owned(),
        Some(libc::SYS_wait4 | libc::SYS_waitid) => "wait for a child".to_owned(),
        Some(n) if n >= 0 => format!("system call {n}"),
        // `running` (in user space) as `syscall` saw it, or unknown.
        _ => return if state == "D" { "in the kernel (disk)".to_owned() } else { format!("state {state}") },
    };
    let wchan = wchan.trim();
    if wchan.is_empty() || wchan == "0" {
        format!("waiting in {call}")
    } else {
        format!("waiting in {call} at {wchan}")
    }
}

/// Lets a warning through at most every [`WARN_EVERY`], counting the
/// ones held back.
#[derive(Default)]
struct Limiter {
    last: Option<Instant>,
    quiet: u32,
}

impl Limiter {
    /// `Some(held back since the last one)` if a warning may be logged
    /// at `now`.
    fn warn(&mut self, now: Instant) -> Option<u32> {
        if self.last.is_some_and(|t| now.duration_since(t) < WARN_EVERY) {
            self.quiet += 1;
            return None;
        }
        self.last = Some(now);
        Some(std::mem::take(&mut self.quiet))
    }
}

/// Keeps the leading identifier written to it (a `Debug` variant name).
struct NameOnly(String);

impl std::fmt::Write for NameOnly {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        for c in s.chars() {
            if c.is_alphanumeric() || c == '_' {
                self.0.push(c);
            } else {
                // Stop formatting: the rest are fields.
                return Err(std::fmt::Error);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    #[allow(dead_code)]
    enum Event {
        Lock,
        Background { big: Vec<u8> },
        Overview(bool),
    }

    #[test]
    fn events_are_named_by_their_variant() {
        let name = |e: &Event| {
            let mut n = NameOnly(String::new());
            let _ = write!(n, "{e:?}");
            n.0
        };
        assert_eq!(name(&Event::Lock), "Lock");
        assert_eq!(name(&Event::Background { big: vec![0; 1000] }), "Background");
        assert_eq!(name(&Event::Overview(true)), "Overview");
    }

    #[test]
    fn warnings_are_rate_limited() {
        let mut limiter = Limiter::default();
        let t0 = Instant::now();
        assert_eq!(limiter.warn(t0), Some(0));
        assert_eq!(limiter.warn(t0 + Duration::from_secs(1)), None);
        assert_eq!(limiter.warn(t0 + Duration::from_secs(2)), None);
        assert_eq!(limiter.warn(t0 + WARN_EVERY + Duration::from_secs(1)), Some(2), "and how many were held back");
    }

    #[test]
    fn wayland_events_are_named_by_interface_and_variant() {
        let mut n = NameOnly("wl_output.".to_owned());
        let _ = write!(n, "{:?}", Event::Background { big: vec![1] });
        assert_eq!(n.0, "wl_output.Background");
    }

    #[test]
    fn the_slowest_steps_come_first() {
        let steps = vec![
            (Cow::Borrowed("draw panel"), Duration::from_millis(7)),
            (Cow::Borrowed("dock update"), Duration::from_millis(900)),
            (Cow::Borrowed("draw dock"), Duration::from_millis(40)),
            (Cow::Borrowed("draw overview"), Duration::from_millis(5)),
        ];
        assert_eq!(slowest(&steps), "dock update 900 ms, draw dock 40 ms, draw panel 7 ms");
        assert_eq!(slowest(&[]), "");
    }

    #[test]
    fn the_step_inside_that_took_the_time_is_named_by_its_path() {
        let steps = vec![
            (Cow::Borrowed("wl_output.new_output > dock update > read installed apps"), Duration::from_millis(18_600)),
            (Cow::Borrowed("wl_output.new_output > dock update"), Duration::from_millis(18_601)),
            (Cow::Borrowed("wl_output.new_output"), Duration::from_millis(18_602)),
            (Cow::Borrowed("zwlr_layer_surface_v1.configure > draw panel"), Duration::from_millis(30)),
            // Half of it in one step: both are named.
            (Cow::Borrowed("zwlr_layer_surface_v1.configure"), Duration::from_millis(60)),
        ];
        assert_eq!(
            slowest(&steps),
            "wl_output.new_output > dock update > read installed apps 18600 ms, zwlr_layer_surface_v1.configure 60 ms, zwlr_layer_surface_v1.configure > draw panel 30 ms"
        );
    }

    /// Tests that use the watchdog's state take turns.
    static SHARED: Mutex<()> = Mutex::new(());

    #[test]
    fn nested_scopes_are_recorded_with_their_path() {
        let _turn = SHARED.lock().unwrap_or_else(|e| e.into_inner());
        // On a thread of its own, watched as the UI's.
        std::thread::spawn(|| {
            state().thread = Some(std::thread::current().id());
            let outer = scope("Wayland events");
            {
                let _handler = scope("wl_output.new_output");
                let _inner = scope("dock update");
                std::thread::sleep(STEP + Duration::from_millis(2));
            }
            let steps: Vec<String> = state().steps.iter().map(|(w, _)| w.to_string()).collect();
            assert_eq!(steps, ["wl_output.new_output > dock update", "wl_output.new_output"]);
            assert!(on_ui_thread());
            drop(outer);
            assert!(state().steps.is_empty(), "taken when the outermost work ends");
            state().thread = None;
        })
        .join()
        .unwrap();
        assert!(!on_ui_thread());
    }

    #[test]
    fn the_most_seen_sample_is_named_with_its_share() {
        let mut samples = Vec::new();
        for seen in ["a (running)", "b (waiting in futex (a lock))", "b (waiting in futex (a lock))", "b (waiting in futex (a lock))"] {
            sample(&mut samples, seen.to_owned());
        }
        assert_eq!(mostly(&samples), "b (waiting in futex (a lock)) 75%");
        assert_eq!(mostly(&[]), "");
    }

    #[test]
    fn thread_states_are_described() {
        let stat = |state: &str| format!("4242 (ui (main) x) {state} 1 2 3");
        assert_eq!(describe_thread(&stat("R"), "running", "0"), "running");
        assert_eq!(describe_thread(&stat("S"), &format!("{} 0x7f 0x80", libc::SYS_futex), "futex_wait_queue"), "waiting in futex (a lock) at futex_wait_queue");
        assert_eq!(describe_thread(&stat("S"), &format!("{} 0x1", libc::SYS_ppoll), "0"), "waiting in poll");
        assert_eq!(describe_thread(&stat("D"), "running", ""), "in the kernel (disk)");
        assert_eq!(describe_thread("", "", ""), "state ?");
    }

    #[test]
    fn this_thread_can_be_described() {
        // SAFETY: gettid has no preconditions.
        let me = thread_state(unsafe { libc::gettid() });
        assert_eq!(me, "running", "the thread reading its own state runs");
    }

    #[test]
    fn scopes_off_the_watched_thread_do_nothing() {
        let _turn = SHARED.lock().unwrap_or_else(|e| e.into_inner());
        // No `start` in this test thread: nothing is recorded.
        let outer = scope("outer");
        assert!(!outer.active);
        drop(outer);
        assert!(state().stack.is_empty());
    }
}
