//! The hidden/visible state of running applications, owned by the AppKit main thread.
//!
//! `NSRunningApplication.isHidden` is a dynamic AppKit property. It is maintained by the main run
//! loop, and on macOS 27 a background-thread read can enter LaunchServices' connection setup and
//! abort in libdispatch (`dispatch_sync called on queue already owned by current thread`; measured
//! crash 2026-12-10 10:56). Worker threads therefore never read it: the main thread keeps this
//! cache, and workers consume either the live cache (the Dock's hide confirmation) or one immutable
//! snapshot taken at the start of a collection pass.
//!
//! All writes happen on the main thread and every AppKit read happens before the lock is taken, so
//! a worker can never observe a half-updated cache or block the main thread behind a lock it is
//! itself holding. A pid is only trusted together with the process start time it was recorded
//! against, so a recycled PID cannot inherit another instance's hidden state.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::{LazyLock, Mutex, RwLock};
use std::time::{Duration, Instant};

use objc2::runtime::{AnyObject, Sel};
use objc2::{class, msg_send, sel};

use crate::app_identity;
use crate::{assert_main_thread, is_main_thread, log_debug};

/// How long the main-thread cache stays fresh enough to keep reusing without a full recalibration.
/// The lifecycle backstop runs every five seconds; this makes the recalibration a bounded extra.
const REFRESH_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Entry {
    hidden: bool,
    process_start_time_us: Option<u64>,
    /// When this entry was last written. The Dock's hide confirmation uses it to require an update
    /// from AFTER its request instead of accepting a stale `true` from before it.
    updated_at: Instant,
}

impl Entry {
    /// A recorded state answers only for the same process instance. Either side missing an identity
    /// is unknown, never a match.
    fn matches(&self, process_start_time_us: Option<u64>) -> bool {
        self.process_start_time_us.is_some() && self.process_start_time_us == process_start_time_us
    }
}

/// Insert a visibility/activation entry only if it describes the instance already recorded, or if
/// the cache has no proven instance for the pid. A delayed notification from an older instance must
/// not overwrite the newer one.
fn note_visibility(entries: &mut HashMap<i32, Entry>, pid: i32, entry: Entry) -> bool {
    match entries.get(&pid) {
        Some(existing)
            if existing
                .process_start_time_us
                .is_some_and(|start| Some(start) != entry.process_start_time_us) =>
        {
            false
        }
        _ => {
            entries.insert(pid, entry);
            true
        }
    }
}

/// A launch is a new instance: replace an older one, but never a newer one (start times are
/// monotonic for process launches, so a delayed older launch cannot reclaim the pid).
fn note_launch(entries: &mut HashMap<i32, Entry>, pid: i32, entry: Entry) -> bool {
    match entries.get(&pid) {
        Some(existing)
            if existing
                .process_start_time_us
                .zip(entry.process_start_time_us)
                .is_some_and(|(old, new)| old > new) =>
        {
            false
        }
        _ => {
            entries.insert(pid, entry);
            true
        }
    }
}

/// Remove only the instance that actually terminated. A late terminate for a recycled pid must not
/// erase the new instance's entry; when the identity cannot be proven, leave the cache for the next
/// calibration instead of guessing.
fn note_termination(entries: &mut HashMap<i32, Entry>, pid: i32, start: Option<u64>) -> bool {
    let Some(start) = start else {
        return false;
    };
    if entries
        .get(&pid)
        .is_some_and(|entry| entry.process_start_time_us == Some(start))
    {
        entries.remove(&pid);
        return true;
    }
    false
}

static ENTRIES: LazyLock<RwLock<HashMap<i32, Entry>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));
static LAST_REFRESH: Mutex<Option<Instant>> = Mutex::new(None);
/// Set after the Workspace observers are registered: the first lifecycle backstop (after the main
/// run loop has processed events) must calibrate once, even though the startup seed is recent.
static CALIBRATE_ON_NEXT_BACKSTOP: AtomicBool = AtomicBool::new(false);

/// One collection pass's immutable copy of the cache.
///
/// A pass uses one snapshot for every AX chunk, CG fallback and card flag, so a hide/unhide arriving
/// mid-pass cannot make half of the pass describe the old state and the other half the new one. The
/// main thread requests a lifecycle refresh on every real state change, which supersedes it.
#[derive(Clone, Debug, Default)]
pub(crate) struct HiddenSnapshot {
    entries: HashMap<i32, Entry>,
}

impl HiddenSnapshot {
    /// Copy the current cache. Worker-safe: no AppKit call, only the read lock.
    pub(crate) fn current() -> Self {
        Self {
            entries: ENTRIES.read().map(|e| e.clone()).unwrap_or_default(),
        }
    }

    /// The state for this exact process instance, or `None` when the cache does not know it.
    pub(crate) fn is_hidden(&self, pid: i32, process_start_time_us: Option<u64>) -> Option<bool> {
        let entry = self.entries.get(&pid)?;
        entry.matches(process_start_time_us).then_some(entry.hidden)
    }
}

/// The state for this instance only if it was written at or after `since`. The Dock's hide
/// confirmation uses this so a `true` from before its hide request cannot confirm the request.
pub(crate) fn is_hidden_since(
    pid: i32,
    process_start_time_us: Option<u64>,
    since: Instant,
) -> Option<bool> {
    let entries = ENTRIES.read().ok()?;
    let entry = entries.get(&pid)?;
    (entry.matches(process_start_time_us) && entry.updated_at >= since).then_some(entry.hidden)
}

/// Build the initial cache before the first collection. Main thread only.
pub(crate) fn seed_on_main() {
    assert_main_thread("hidden_apps::seed_on_main");
    refresh_on_main();
}

/// Ask the first lifecycle backstop, which runs after the main run loop has started processing
/// events, to calibrate once. The startup seed ran before the observers existed, so a hide/unhide
/// in that gap has no notification of its own.
pub(crate) fn calibrate_on_next_backstop() {
    CALIBRATE_ON_NEXT_BACKSTOP.store(true, Ordering::Release);
}

/// Re-read every running application's hidden state, at most once per [`REFRESH_INTERVAL`].
/// Called from the main-thread lifecycle backstop, which covers a hide/unhide notification that was
/// not delivered (or arrived before the observers were registered).
pub(crate) fn refresh_if_stale_on_main() -> bool {
    assert_main_thread("hidden_apps::refresh_if_stale_on_main");
    let forced = CALIBRATE_ON_NEXT_BACKSTOP.swap(false, Ordering::AcqRel);
    let stale = LAST_REFRESH
        .lock()
        .map(|last| last.is_none_or(|last| last.elapsed() >= REFRESH_INTERVAL))
        .unwrap_or(true);
    if forced || stale {
        refresh_on_main()
    } else {
        false
    }
}

/// Rebuild the whole cache from `NSWorkspace.runningApplications`. Main thread only.
fn refresh_on_main() -> bool {
    assert_main_thread("hidden_apps::refresh_on_main");
    let started = Instant::now();
    let entries = unsafe { read_running_application_states() };
    let Some(entries) = entries else {
        // Keep the previous cache: an unreadable Workspace is not evidence that every app is
        // visible, and clearing here would silently disable the hidden filter.
        log_debug!("[hidden] app-state refresh skipped: the Workspace could not be read");
        return false;
    };
    let count = entries.len();
    let changed = ENTRIES
        .read()
        .map(|old| {
            old.len() != entries.len()
                || entries.iter().any(|(pid, new)| {
                    old.get(pid).is_none_or(|current| {
                        current.hidden != new.hidden
                            || current.process_start_time_us != new.process_start_time_us
                    })
                })
        })
        .unwrap_or(true);
    if let Ok(mut slot) = ENTRIES.write() {
        *slot = entries;
    }
    if let Ok(mut last) = LAST_REFRESH.lock() {
        *last = Some(Instant::now());
    }
    log_debug!(
        "[hidden] app-state refresh: pid_count={count} changed={changed} elapsed_ms={}",
        started.elapsed().as_millis()
    );
    changed
}

/// Read every running application's pid, start time and hidden flag on the main thread.
unsafe fn read_running_application_states() -> Option<HashMap<i32, Entry>> {
    objc2::rc::autoreleasepool(|_| {
        let workspace: *mut AnyObject = msg_send![class!(NSWorkspace), sharedWorkspace];
        if workspace.is_null() {
            return None;
        }
        let applications: *mut AnyObject = msg_send![workspace, runningApplications];
        if applications.is_null() {
            return None;
        }
        let count: usize = msg_send![applications, count];
        let updated_at = Instant::now();
        let mut entries = HashMap::with_capacity(count);
        for index in 0..count {
            let app: *mut AnyObject = msg_send![applications, objectAtIndex: index];
            if app.is_null() {
                continue;
            }
            let pid: i32 = msg_send![app, processIdentifier];
            if pid <= 0 {
                continue;
            }
            let hidden: bool = msg_send![app, isHidden];
            let process_start_time_us = app_identity::identity_process_start_time_of_app(app, pid);
            entries.insert(
                pid,
                Entry {
                    hidden,
                    process_start_time_us,
                    updated_at,
                },
            );
        }
        Some(entries)
    })
}

/// The process instance a notification's application object names, using ONLY the object's own
/// `launchDate`. Unlike the full identity helper this never falls back to a pid lookup: a stale
/// notification object without a launch date would otherwise borrow the CURRENT process's start
/// time and pass the instance check for a recycled pid.
unsafe fn notification_start_time(app: *mut AnyObject, _pid: i32) -> Option<u64> {
    let launch_date: *mut AnyObject = msg_send![app, launchDate];
    if launch_date.is_null() {
        return None;
    }
    let seconds: f64 = msg_send![launch_date, timeIntervalSince1970];
    if seconds.is_finite() && seconds >= 0.0 {
        Some((seconds * 1_000_000.0) as u64)
    } else {
        None
    }
}

/// A hide/unhide notification for `pid`. The notification's application object supplies the exact
/// process instance the state belongs to. Main thread only.
pub(crate) unsafe fn note_hidden_on_main(app: *mut AnyObject, pid: i32, hidden: bool) {
    assert_main_thread("hidden_apps::note_hidden_on_main");
    if app.is_null() || pid <= 0 {
        return;
    }
    let Some(process_start_time_us) = notification_start_time(app, pid) else {
        return;
    };
    if let Ok(mut entries) = ENTRIES.write() {
        let _ = note_visibility(
            &mut entries,
            pid,
            Entry {
                hidden,
                process_start_time_us: Some(process_start_time_us),
                updated_at: Instant::now(),
            },
        );
    }
}

/// A launch notification: record the new instance and its current hidden flag. Main thread only.
pub(crate) unsafe fn note_launched_on_main(app: *mut AnyObject, pid: i32) {
    assert_main_thread("hidden_apps::note_launched_on_main");
    if app.is_null() || pid <= 0 {
        return;
    }
    let Some(process_start_time_us) = notification_start_time(app, pid) else {
        return;
    };
    let hidden: bool = msg_send![app, isHidden];
    if let Ok(mut entries) = ENTRIES.write() {
        let _ = note_launch(
            &mut entries,
            pid,
            Entry {
                hidden,
                process_start_time_us: Some(process_start_time_us),
                updated_at: Instant::now(),
            },
        );
    }
}

/// An activation means the application is showing; clearing a stale hidden flag here keeps a peek
/// activation from inheriting an old hide notification. Main thread only.
/// Clear a stale hidden flag for the app that just became active. Returns whether the previous
/// entry claimed this instance was hidden, so the caller can invalidate an in-flight result only
/// when the state actually changed.
pub(crate) unsafe fn note_activated_on_main(app: *mut AnyObject, pid: i32) -> bool {
    assert_main_thread("hidden_apps::note_activated_on_main");
    if app.is_null() || pid <= 0 {
        return false;
    }
    let Some(process_start_time_us) = notification_start_time(app, pid) else {
        return false;
    };
    let Ok(mut entries) = ENTRIES.write() else {
        return false;
    };
    let was_hidden = entries.get(&pid).is_some_and(|entry| {
        entry.hidden && entry.process_start_time_us == Some(process_start_time_us)
    });
    let _ = note_visibility(
        &mut entries,
        pid,
        Entry {
            hidden: false,
            process_start_time_us: Some(process_start_time_us),
            updated_at: Instant::now(),
        },
    );
    was_hidden
}

/// A terminate notification: drop the instance's entry so a recycled pid starts unknown. Main thread
/// only.
pub(crate) unsafe fn note_terminated_on_main(app: *mut AnyObject, pid: i32) {
    assert_main_thread("hidden_apps::note_terminated_on_main");
    if app.is_null() || pid <= 0 {
        return;
    }
    let start = notification_start_time(app, pid);
    if let Ok(mut entries) = ENTRIES.write() {
        let _ = note_termination(&mut entries, pid, start);
    }
}

/// One in-flight main-thread sample requested by the close transaction.
struct HiddenSampleRequest {
    pid: i32,
    process_start_time_us: Option<u64>,
    /// Absolute deadline for the requester. The main thread drops an expired request instead of
    /// spending its budget on a request nobody is waiting for any more.
    expires_at: Instant,
    reply: SyncSender<Option<bool>>,
}

/// A close transaction has at most a few samples in flight; a bounded queue keeps a blocked main
/// thread from accumulating one per attempt.
const MAX_SAMPLE_REQUESTS: usize = 8;

static SAMPLE_REQUESTS: LazyLock<Mutex<Vec<HiddenSampleRequest>>> =
    LazyLock::new(|| Mutex::new(Vec::new()));

/// The current hidden state for one process instance, sampled on the AppKit main thread and bounded
/// by `budget`.
///
/// The close transaction must not use the collection cache here: the app can hide after the close,
/// and a stale `false` would make the recheck read "no user window left" and request a quit. A
/// timeout, a missing identity or an unreadable answer is `None`, and the caller must decline the
/// auto-quit rather than treat it as visible.
pub(crate) fn current_within(
    pid: i32,
    process_start_time_us: Option<u64>,
    budget: Duration,
) -> Option<bool> {
    if pid <= 0 || process_start_time_us.is_none() {
        return None;
    }
    if is_main_thread() {
        return current_on_main(pid, process_start_time_us);
    }
    if budget.is_zero() {
        return None;
    }
    let target = crate::CONTROLLER
        .lock()
        .ok()
        .and_then(|slot| slot.as_ref().map(|target| target.0))?;
    let deadline = Instant::now() + budget;
    let (reply, answer) = sync_channel(1);
    {
        let mut queue = SAMPLE_REQUESTS.lock().ok()?;
        let now = Instant::now();
        queue.retain(|request| request.expires_at > now);
        if queue.len() >= MAX_SAMPLE_REQUESTS {
            log_debug!("[hidden] sample queue full; dropping pid={pid}");
            return None;
        }
        queue.push(HiddenSampleRequest {
            pid,
            process_start_time_us,
            expires_at: deadline,
            reply,
        });
    }
    unsafe {
        let _: () = msg_send![
            target,
            performSelectorOnMainThread: sel!(handleHiddenStateSample:),
            withObject: std::ptr::null::<AnyObject>(),
            waitUntilDone: objc2::runtime::Bool::NO
        ];
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    match answer.recv_timeout(remaining) {
        Ok(value) if Instant::now() <= deadline => value,
        Ok(_) => None,
        Err(_) => {
            log_debug!(
                "[hidden] main-thread sample timed out: pid={} budget_ms={}",
                pid,
                budget.as_millis()
            );
            None
        }
    }
}

/// Execute the queued samples that have not expired, in order. Split from the AppKit read so the
/// deadline rule is assertable without a screen: an expired request must not spend main-thread time
/// that a still-valid request behind it is waiting for.
fn drain_sample_requests(
    requests: Vec<HiddenSampleRequest>,
    mut now: impl FnMut() -> Instant,
    mut sample: impl FnMut(i32, Option<u64>) -> Option<bool>,
) -> usize {
    let mut executed = 0;
    for request in requests {
        if request.expires_at <= now() {
            continue;
        }
        let answer = sample(request.pid, request.process_start_time_us);
        // The sample itself can cross this request's deadline (or the deadline of a request after
        // it); a caller that has already timed out must not receive a late answer.
        if request.expires_at <= now() {
            continue;
        }
        let _ = request.reply.send(answer);
        executed += 1;
    }
    executed
}

/// Main-thread drain for the samples `current_within` queued from worker threads.
pub(crate) extern "C" fn on_sample_requested(
    _self: *mut std::ffi::c_void,
    _cmd: Sel,
    _arg: *mut std::ffi::c_void,
) {
    crate::callback_guard::void("hidden_apps_sample", || {
        let requests = SAMPLE_REQUESTS
            .lock()
            .map(|mut queue| std::mem::take(&mut *queue))
            .unwrap_or_default();
        drain_sample_requests(requests, Instant::now, current_on_main);
    });
}

/// The actual AppKit read. Main thread only; the caller owns the process-instance check.
fn current_on_main(pid: i32, process_start_time_us: Option<u64>) -> Option<bool> {
    assert_main_thread("hidden_apps::current_on_main");
    unsafe {
        objc2::rc::autoreleasepool(|_| {
            let app: *mut AnyObject = msg_send![
                class!(NSRunningApplication),
                runningApplicationWithProcessIdentifier: pid
            ];
            if app.is_null() {
                return None;
            }
            let current = app_identity::identity_process_start_time_of_app(app, pid);
            if process_start_time_us.is_none() || current != process_start_time_us {
                return None;
            }
            Some(msg_send![app, isHidden])
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{
        drain_sample_requests, note_launch, note_termination, note_visibility, Entry,
        HiddenSampleRequest, HiddenSnapshot,
    };
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::mpsc::sync_channel;
    use std::time::{Duration, Instant};

    fn snapshot(entries: &[(i32, bool, Option<u64>)]) -> HiddenSnapshot {
        HiddenSnapshot {
            entries: entries
                .iter()
                .map(|&(pid, hidden, process_start_time_us)| {
                    (
                        pid,
                        Entry {
                            hidden,
                            process_start_time_us,
                            updated_at: Instant::now(),
                        },
                    )
                })
                .collect::<HashMap<_, _>>(),
        }
    }

    #[test]
    fn a_snapshot_answers_only_for_the_recorded_process_instance() {
        let snapshot = snapshot(&[(7, true, Some(1000))]);
        assert_eq!(snapshot.is_hidden(7, Some(1000)), Some(true));
        assert_eq!(snapshot.is_hidden(7, Some(2000)), None);
        assert_eq!(snapshot.is_hidden(7, None), None);
    }

    #[test]
    fn an_unknown_pid_is_unknown_not_visible() {
        let snapshot = snapshot(&[]);
        assert_eq!(snapshot.is_hidden(7, Some(1000)), None);
    }

    #[test]
    fn an_entry_without_an_identity_never_matches() {
        let snapshot = snapshot(&[(7, true, None)]);
        assert_eq!(snapshot.is_hidden(7, None), None);
        assert_eq!(snapshot.is_hidden(7, Some(1000)), None);
    }

    fn entry(hidden: bool, start: u64) -> Entry {
        Entry {
            hidden,
            process_start_time_us: Some(start),
            updated_at: Instant::now(),
        }
    }

    #[test]
    fn a_visibility_notification_from_an_older_instance_does_not_overwrite_the_newer_one() {
        let mut entries = HashMap::from([(7, entry(false, 200))]);
        assert!(!note_visibility(&mut entries, 7, entry(true, 100)));
        assert_eq!(entries.get(&7).map(|e| e.hidden), Some(false));
        assert!(note_visibility(&mut entries, 7, entry(true, 200)));
        assert_eq!(entries.get(&7).map(|e| e.hidden), Some(true));
    }

    #[test]
    fn a_delayed_launch_from_an_older_instance_does_not_overwrite_the_newer_one() {
        let mut entries = HashMap::from([(7, entry(true, 200))]);
        assert!(!note_launch(&mut entries, 7, entry(false, 100)));
        assert_eq!(entries.get(&7).map(|e| e.hidden), Some(true));
    }

    #[test]
    fn a_delayed_terminate_from_an_older_instance_does_not_remove_the_newer_one() {
        let mut entries = HashMap::from([(7, entry(true, 200))]);
        assert!(!note_termination(&mut entries, 7, Some(100)));
        assert!(entries.contains_key(&7));
        assert!(note_termination(&mut entries, 7, Some(200)));
        assert!(!entries.contains_key(&7));
    }

    #[test]
    fn only_unexpired_samples_execute_and_the_valid_one_still_answers() {
        let now = Instant::now();
        let (expired_tx, expired_rx) = sync_channel(1);
        let (valid_tx, valid_rx) = sync_channel(1);
        let requests = vec![
            HiddenSampleRequest {
                pid: 1,
                process_start_time_us: Some(1),
                expires_at: now - Duration::from_millis(1),
                reply: expired_tx,
            },
            HiddenSampleRequest {
                pid: 2,
                process_start_time_us: Some(2),
                expires_at: now + Duration::from_secs(1),
                reply: valid_tx,
            },
        ];
        let executed = drain_sample_requests(
            requests,
            || now,
            |pid, _start| {
                assert_eq!(pid, 2, "the expired request must not be sampled");
                Some(true)
            },
        );
        assert_eq!(executed, 1);
        assert_eq!(valid_rx.try_recv(), Ok(Some(true)));
        assert!(expired_rx.try_recv().is_err());
    }

    #[test]
    fn a_request_that_expires_while_an_earlier_sample_runs_is_not_executed_or_answered() {
        let now = Instant::now();
        let (first_tx, first_rx) = sync_channel(1);
        let (second_tx, second_rx) = sync_channel(1);
        let requests = vec![
            HiddenSampleRequest {
                pid: 1,
                process_start_time_us: Some(1),
                expires_at: now + Duration::from_secs(1),
                reply: first_tx,
            },
            HiddenSampleRequest {
                pid: 2,
                process_start_time_us: Some(2),
                expires_at: now + Duration::from_millis(1),
                reply: second_tx,
            },
        ];
        let clock = std::cell::Cell::new(now);
        let executed = drain_sample_requests(
            requests,
            || clock.get(),
            |pid, _start| {
                assert_eq!(pid, 1);
                // The first AppKit query consumed the second request's whole budget.
                clock.set(now + Duration::from_millis(2));
                Some(true)
            },
        );
        assert_eq!(executed, 1);
        assert_eq!(first_rx.try_recv(), Ok(Some(true)));
        assert!(second_rx.try_recv().is_err());
    }

    #[test]
    fn notification_writes_never_use_the_pid_start_time_fallback() {
        // `identity_process_start_time_of_app` falls back to a libproc pid lookup when an object
        // has no launchDate. For a stale notification object that would borrow the CURRENT
        // process's start time and let a late terminate/hide pass the instance check. Only the two
        // non-notification readers may use it; all four notification writers must use the
        // launchDate-only helper.
        let source = include_str!("hidden_apps.rs");
        let production = source.split("mod tests").next().unwrap_or(source);
        assert_eq!(
            production
                .matches("app_identity::identity_process_start_time_of_app")
                .count(),
            2,
            "the full identity helper is for the seed and the current-instance sample only"
        );
        assert_eq!(
            production
                .matches("notification_start_time(app, pid)")
                .count(),
            4,
            "hide, launch, activation and terminate must use the launchDate-only identity"
        );
    }

    #[test]
    fn appkit_hidden_reads_are_confined_to_this_module() {
        // The crash this module exists to prevent was a worker calling
        // `[NSRunningApplication isHidden]`. Scan the source so a later edit cannot quietly
        // reintroduce the same call in a collector, the close transaction, or the Dock hide path.
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        collect_rust_files(&root, &mut files);
        let mut offenders = Vec::new();
        for file in files {
            if file
                == Path::new(env!("CARGO_MANIFEST_DIR")).join("src/window_collector/hidden_apps.rs")
            {
                continue;
            }
            let Ok(source) = std::fs::read_to_string(&file) else {
                continue;
            };
            let pattern = ["msg_send![", "app, isHidden]"].concat();
            if source.contains(&pattern) {
                offenders.push(file);
            }
        }
        assert!(
            offenders.is_empty(),
            "AppKit hidden reads leaked out of the main-thread cache: {offenders:?}"
        );
    }

    fn collect_rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect_rust_files(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                out.push(path);
            }
        }
    }
}
