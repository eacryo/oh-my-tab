//! The directories Finder consults this extension for.
//!
//! Finder offers the menu only inside the directories the extension declares, and a declared
//! directory's subtree does not cross a filesystem boundary: `"/"` covers the boot volume, while a
//! mounted volume needs its own root. The app owns the policy (the setting) and this process owns
//! the mechanism (`FIFinderSyncController.directoryURLs`), so the app publishes a versioned set,
//! the extension installs it and reports back the set it actually installed.
//!
//! Covering a volume also makes Finder replace that volume's icon with this extension's, which is
//! why the fallback before the app says anything is the boot volume alone: the extension must
//! never widen its own scope.

use std::sync::{Mutex, OnceLock};

use finder_protocol::RootSet;
use objc2::runtime::{AnyObject, Bool};
use objc2::{class, msg_send};

use crate::ffi::{log, nsstring, nsstring_to_rust};

/// The set installed before the app has published one.
///
/// Version 0 is deliberately below any version the app stamps, so the first set it sends is
/// always adopted even when the launch instance happens to match the cached one.
fn boot_only() -> RootSet {
    RootSet {
        version: 0,
        paths: vec!["/".to_string()],
    }
}

/// A set the controller accepted, and the app launch it belongs to.
#[derive(Clone, PartialEq)]
struct AppliedSet {
    owner: String,
    set: RootSet,
}

struct Roots {
    /// The newest set the app published, or [`boot_only`] before the first one.
    desired: RootSet,
    /// The app instance `desired` belongs to. A restarted app starts its version counter over, so
    /// a number is only comparable within one instance, and a set published by the previous
    /// instance (a volume it asked us to cover) must not outlive it.
    owner: String,
    /// What was last handed to the controller, together with the launch that asked for it. `None`
    /// means the controller refused us (nil, an unusable URL, or the extension context was not
    /// ready), so the next app message retries. The owner travels with the set: a restored launch
    /// that fails to install must not inherit — or be credited with — the previous launch's set.
    applied: Option<AppliedSet>,
    /// The last set reported back, so the ten-second sync does not resend unchanged paths.
    reported: Option<RootSet>,
    /// App launch instances that are gone. A message posted by one of them before it died can be
    /// delivered after its successor's, and it must not take the set back — least of all re-cover a
    /// volume the new instance turned off.
    retired: Vec<String>,
}

fn roots() -> &'static Mutex<Roots> {
    static ROOTS: OnceLock<Mutex<Roots>> = OnceLock::new();
    ROOTS.get_or_init(|| {
        Mutex::new(Roots {
            desired: boot_only(),
            owner: String::new(),
            applied: None,
            reported: None,
            retired: Vec::new(),
        })
    })
}

/// Install the boot volume at startup. The controller may still be unavailable here; the next
/// message from the app retries through [`retry_pending`].
pub(crate) fn install_initial() {
    retry_pending();
}

/// Whether a published set supersedes the one in force.
///
/// Within one app instance the version decides: a late message (a mount, a switch and a periodic
/// sync can cross on the wire) carries an older version and must not undo a newer set, while an
/// equal version is the app's current set and is re-installed — that is how a local revert to the
/// boot volume recovers, because the app does not stamp a new number for a set it never changed.
/// A different instance’s set is always adopted: its counter starts over.
pub(crate) fn should_adopt(current: u64, incoming: u64, same_owner: bool) -> bool {
    !same_owner || incoming >= current
}

/// Whether the applied set still needs to be reported to the app.
pub(crate) fn report_is_due(previous: Option<&RootSet>, applied: &RootSet) -> bool {
    previous != Some(applied)
}

/// The paths that can be declared, `/` first.
///
/// The message crosses a process boundary that any local process can post to, so this side does
/// not trust its contents: a relative path, an empty one or one with an embedded NUL is dropped
/// instead of reaching `fileURLWithPath:`, and the boot volume is always there — a set without it
/// would take the menu away from the startup disk.
pub(crate) fn sanitise(paths: &[String]) -> Vec<String> {
    let mut roots = vec!["/".to_string()];
    for path in paths {
        if path.is_empty() || path.contains('\0') || !path.starts_with('/') {
            continue;
        }
        let trimmed = path.trim_end_matches('/');
        let normalised = if trimmed.is_empty() { "/" } else { trimmed };
        if !roots.iter().any(|known| known == normalised) {
            roots.push(normalised.to_string());
        }
    }
    roots
}

/// How many dead instances are remembered. A message that old is not late, it is spoofed.
const RETIRED_LIMIT: usize = 8;

/// Remember that an app launch is gone, so its late messages are dropped instead of reclaiming the
/// set it used to own.
pub(crate) fn retire(instance: &str) {
    if instance.is_empty() {
        return;
    }
    let mut state = roots()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if state.retired.iter().any(|known| known == instance) {
        return;
    }
    state.retired.push(instance.to_string());
    while state.retired.len() > RETIRED_LIMIT {
        state.retired.remove(0);
    }
}

/// Whether this instance belongs to a launch the extension has already seen go away.
pub(crate) fn is_retired(instance: &str) -> bool {
    !instance.is_empty()
        && roots()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retired
            .iter()
            .any(|known| known == instance)
}

/// Admit a message from `incoming`, which is the instance currently in force or a new one.
///
/// A message from a launch the extension has already seen go away is refused, and a message from a
/// new launch retires the instance it supersedes in the same step — the two orders that once let a
/// dead launch reclaim its set (A → B → late A, and quit A → late A) cannot be reached from outside
/// this function.
pub(crate) fn admit(
    current: &str,
    incoming: &str,
    incoming_verified: Option<bool>,
    current_silent: bool,
) -> bool {
    // The message channel is open to any process on the machine, so the identity is validated
    // before it can become the launch in force: an instance whose pid or launch time cannot be
    // read would otherwise be stored as the owner and then be treated as alive forever, keeping a
    // real app out.
    if !instance_is_valid(incoming) || is_retired(incoming) {
        return false;
    }
    if current.is_empty() || current == incoming {
        return true;
    }
    // A message can overtake the one that replaced its sender (the extension may hear B first and
    // an A message posted before A died second). A publisher whose process is gone is never a
    // successor, and a live process alone does not make it one: a zombie or a reused pid answers
    // `kill` for a launch that is gone, so the launch time decides.
    if instance_pid(incoming).is_some_and(|pid| !process_is_alive(pid)) {
        return false;
    }
    let current_alive = instance_pid(current).is_none_or(process_is_alive);
    // One process cannot relaunch under the same pid while it is running, so two instances with the
    // same pid and different stamps mean a forged stamp — unless the pid has been silent long
    // enough that the old process is gone and the number was simply reused by the next launch.
    if current_alive && instance_pid(current) == instance_pid(incoming) && !current_silent {
        return false;
    }
    // With the incumbent still running, a claim only counts when the claimant is a process of the
    // host app itself: any local process can post on the channel, and a forged newer stamp must not
    // be able to take the extension away from the app that is actually running.
    if current_alive && incoming_verified != Some(true) {
        return false;
    }
    // An owner that has stopped speaking is not evidence of anything — a forged message can be a
    // one-off — so after a silence the app may take the extension back even with an older stamp.
    // That is the recovery path for a takeover whose sender went away.
    let order_ok = may_supersede(
        instance_time(current),
        instance_time(incoming),
        current_alive,
    ) || (current_alive && current_silent);
    if !order_ok {
        return false;
    }
    // A live launch is never retired on the strength of one message: if its replacement turns out
    // to be forged or the app simply keeps talking, the next message can still take the extension
    // back. Only a launch whose process is gone is retired for good, and it can never speak again.
    if !current_alive {
        retire(current);
    }
    true
}

/// Whether a message may take over from the launch in force.
///
/// The instance string is `"<pid>-<nanos>"`; the nanos are the launch time, so the newer launch
/// wins and an older one is a late message. When the incumbent is provably gone the newcomer takes
/// over whatever its timestamp says (a clock that moved backwards must not leave a dead launch in
/// charge). Two instances without a comparable timestamp can only replace a dead incumbent.
pub(crate) fn may_supersede(
    current_time: Option<u64>,
    incoming_time: Option<u64>,
    current_alive: bool,
) -> bool {
    match (current_time, incoming_time) {
        (Some(current), Some(incoming)) => incoming > current || !current_alive,
        _ => !current_alive,
    }
}

/// Whether the instance's pid is a running application with the host bundle id.
///
/// `None` when the process cannot be inspected at all (not an application): the caller treats that
/// as unverified, which is not enough to displace a live incumbent.
pub(crate) fn host_pid_verified(instance: &str, host_bundle_id: &str) -> Option<bool> {
    let pid = instance_pid(instance)?;
    unsafe {
        let app: *mut AnyObject =
            msg_send![class!(NSRunningApplication), runningApplicationWithProcessIdentifier: pid];
        if app.is_null() {
            return None;
        }
        let bundle: *mut AnyObject = msg_send![app, bundleIdentifier];
        if bundle.is_null() {
            return Some(false);
        }
        Some(nsstring_to_rust(bundle) == host_bundle_id)
    }
}

/// Whether an instance string can be ordered and checked at all: a positive pid and a launch time.
pub(crate) fn instance_is_valid(instance: &str) -> bool {
    instance_pid(instance).is_some_and(|pid| pid > 0) && instance_time(instance).is_some()
}

/// The pid embedded in an instance string. The app builds it as `"<pid>-<nanos>"`.
fn instance_pid(instance: &str) -> Option<i32> {
    instance.split('-').next()?.parse().ok()
}

/// The launch time embedded in the same string. The app stamps it from a monotonic clock, so a
/// wall-clock correction cannot reorder two launches, and it is comparable across processes on the
/// same boot.
pub(crate) fn instance_time(instance: &str) -> Option<u64> {
    instance.split_once('-')?.1.parse().ok()
}

/// Whether that process still exists.
///
/// The extension is sandboxed, so `kill` on a foreign process can fail with `EPERM` even though it
/// exists; only "no such process" means the publisher is gone.
fn process_is_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    extern "C" {
        fn kill(pid: i32, signal: i32) -> i32;
    }
    const EPERM: i32 = 1;
    #[allow(non_upper_case_globals)]
    unsafe {
        if kill(pid, 0) == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(EPERM)
    }
}

/// Adopt the set an app instance published (or, without one, fall back to the boot volume under
/// that instance).
pub(crate) fn on_state(host_instance: &str, incoming: Option<RootSet>) {
    {
        let mut state = roots()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Reborrow through the guard once: two field borrows of the guard itself would conflict.
        let state = &mut *state;
        let owner_changed = adopt(
            &mut state.desired,
            &mut state.owner,
            host_instance,
            incoming,
        );
        if owner_changed {
            // The applied set is re-reported under the new instance: the report is per app launch.
            state.reported = None;
        }
    }
    retry_pending();
}

/// Fold one message into the desired state, isolated from the controller so the ordering that the
/// review found broken (a restarted app's menu message before its lower-versioned set) can be
/// asserted without any AppKit.
pub(crate) fn adopt(
    desired: &mut RootSet,
    owner: &mut String,
    host_instance: &str,
    incoming: Option<RootSet>,
) -> bool {
    let mut owner_changed = false;
    if *owner != host_instance {
        *owner = host_instance.to_string();
        *desired = boot_only();
        owner_changed = true;
    }
    if let Some(incoming) = incoming {
        let candidate = RootSet {
            version: incoming.version,
            paths: sanitise(&incoming.paths),
        };
        if should_adopt(desired.version, candidate.version, true) {
            *desired = candidate;
        }
    }
    owner_changed
}

/// Install the desired set when the applied one does not match it (first launch, a controller that
/// was unavailable during `init`, or a set that arrived while the controller was not ready).
pub(crate) fn retry_pending() {
    let (owner, desired, applied_matches) = {
        let state = roots()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let matches = state
            .applied
            .as_ref()
            .is_some_and(|applied| applied.owner == state.owner && applied.set == state.desired);
        (state.owner.clone(), state.desired.clone(), matches)
    };
    if applied_matches {
        return;
    }
    if !is_main_thread() {
        // Finder's controller is an AppKit/FinderSync object; installing from the notification or
        // sync thread would be a use of it off its thread. The next app message retries.
        log("roots: install deferred, not on the main thread");
        return;
    }
    if !install(&desired.paths) {
        log("roots: FIFinderSyncController unavailable; will retry");
        return;
    }
    roots()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .applied = Some(AppliedSet {
        owner,
        set: desired,
    });
}

/// Go back to the boot volume: the app is quitting or gone, so its menus are dead and the extension
/// must stop covering volumes (which is also what gives their Finder icons back).
pub(crate) fn revert() {
    {
        let mut state = roots()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.desired = RootSet {
            // The version is the app's, and the app has not changed its set: keeping the number is
            // what lets the app's next answer (same version, the real paths) be adopted again.
            version: state.desired.version,
            paths: boot_only().paths,
        };
    }
    retry_pending();
}

/// Whether the applied set reaches beyond the boot volume.
pub(crate) fn applied_covers_volumes() -> bool {
    roots()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .applied
        .as_ref()
        .is_some_and(|applied| applied.set.paths.len() > 1)
}

/// One consistent read of the applied set for a heartbeat.
///
/// Taken under one lock so the version, the volume count and the report all describe the same
/// moment: reading them separately let a set applied in between be marked as reported without ever
/// having been sent.
pub(crate) struct SyncSnapshot {
    /// The launch the applied set belongs to. A report is marked only for this owner, so a send
    /// that completes after a restart cannot clear the new launch's pending report.
    pub(crate) owner: String,
    pub(crate) version: Option<u64>,
    /// Paths beyond the boot volume. Rides every heartbeat, so a revert to the boot volume is
    /// visible to the app even if the full report was lost.
    pub(crate) volumes: usize,
    /// The full set, when it changed since the last report.
    pub(crate) report: Option<RootSet>,
}

pub(crate) fn sync_snapshot() -> SyncSnapshot {
    let state = roots()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let applied = state.applied.as_ref();
    SyncSnapshot {
        // The owner of the *applied* set: that is the launch whose set the version and paths
        // describe, and it may not be the launch currently in force (a failed install leaves the
        // previous launch's set in place).
        owner: applied
            .map(|applied| applied.owner.clone())
            .unwrap_or_default(),
        version: applied.map(|applied| applied.set.version),
        volumes: applied.map_or(0, |applied| applied.set.paths.len().saturating_sub(1)),
        report: applied
            .filter(|applied| report_is_due(state.reported.as_ref(), &applied.set))
            .map(|applied| applied.set.clone()),
    }
}

/// Record that exactly this set was delivered. A set applied while the message was being posted is
/// not marked, so the next heartbeat still reports it.
pub(crate) fn mark_reported_set(owner: &str, set: &RootSet) {
    let mut state = roots()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let matches = state
        .applied
        .as_ref()
        .is_some_and(|applied| applied.owner == owner && applied.set == *set);
    if matches {
        state.reported = Some(set.clone());
    }
}

fn is_main_thread() -> bool {
    unsafe {
        let main: Bool = msg_send![class!(NSThread), isMainThread];
        main.as_bool()
    }
}

/// Hand the set to Finder. Returns false when the controller, or any URL, is not usable; the whole
/// set is built before the controller is touched, so a partial set is never installed and never
/// recorded as the applied one.
fn install(paths: &[String]) -> bool {
    let paths = sanitise(paths);
    unsafe {
        let controller: *mut AnyObject =
            msg_send![class!(FIFinderSyncController), defaultController];
        if controller.is_null() {
            return false;
        }
        let set: *mut AnyObject = msg_send![class!(NSMutableSet), set];
        if set.is_null() {
            return false;
        }
        for path in &paths {
            let url: *mut AnyObject = msg_send![class!(NSURL), fileURLWithPath: nsstring(path)];
            if url.is_null() {
                return false;
            }
            let _: () = msg_send![set, addObject: url];
        }
        let count: usize = msg_send![set, count];
        if count != paths.len() {
            return false;
        }
        let _: () = msg_send![controller, setDirectoryURLs: set];
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roots(version: u64, paths: &[&str]) -> RootSet {
        RootSet {
            version,
            paths: paths.iter().map(|path| path.to_string()).collect(),
        }
    }

    #[test]
    fn the_fallback_is_the_boot_volume_only() {
        assert_eq!(boot_only().paths, vec!["/".to_string()]);
        assert_eq!(boot_only().version, 0);
    }

    #[test]
    fn a_newer_or_equal_set_is_adopted_and_an_older_one_is_not() {
        assert!(should_adopt(4, 5, true));
        assert!(
            should_adopt(5, 5, true),
            "the app's current set must be installable again after a local revert"
        );
        assert!(
            !should_adopt(5, 4, true),
            "a late message must not undo a newer set"
        );
    }

    /// A restarted app starts its counter over; its set is the current one whatever the number.
    #[test]
    fn a_new_instance_is_adopted_even_with_a_lower_version() {
        assert!(should_adopt(9, 1, false));
    }

    #[test]
    fn a_report_is_due_only_when_the_applied_set_changed() {
        let applied = roots(1, &["/", "/Volumes/vm"]);
        assert!(report_is_due(None, &applied));
        assert!(!report_is_due(Some(&applied), &applied));
        assert!(report_is_due(Some(&roots(1, &["/"])), &applied));
    }

    /// The declaration always covers the boot volume, whatever the message says: a set without it
    /// would take the menu away from the startup disk.
    #[test]
    fn sanitising_always_keeps_the_boot_volume() {
        assert_eq!(sanitise(&[]), vec!["/"]);
        assert_eq!(
            sanitise(&["/Volumes/vm".to_string()]),
            vec!["/", "/Volumes/vm"]
        );
        assert_eq!(sanitise(&["/".to_string()]), vec!["/"]);
    }

    #[test]
    fn relative_empty_and_nul_paths_are_dropped() {
        let paths = vec![
            "Volumes/vm".to_string(),
            String::new(),
            "/Volumes/vm\0".to_string(),
            "/Volumes/vm/".to_string(),
            "/Volumes/vm".to_string(),
        ];
        assert_eq!(sanitise(&paths), vec!["/", "/Volumes/vm"]);
    }

    /// The sequence the review found: app A published version 5 with an external volume, then a
    /// restarted B sends its menu message first (no set) and only then its own version 1. The old
    /// volume must not survive the restart, and B's lower version must still be adopted.
    #[test]
    fn a_restarted_apps_lower_version_is_adopted_after_its_first_message() {
        let mut desired = roots(5, &["/", "/Volumes/vm"]);
        let mut owner = "A".to_string();

        let changed = adopt(&mut desired, &mut owner, "B", None);
        assert!(changed, "the owner change is a state change");
        assert_eq!(owner, "B");
        assert_eq!(
            desired.paths,
            vec!["/"],
            "A's volume coverage must not survive"
        );

        adopt(
            &mut desired,
            &mut owner,
            "B",
            Some(roots(1, &["/", "/Volumes/vm"])),
        );
        assert_eq!(desired.version, 1);
        assert_eq!(desired.paths, vec!["/", "/Volumes/vm"]);
    }

    /// Within one launch the counter decides; a volume switch turned off by the same app is a
    /// newer set with fewer paths and must be adopted.
    #[test]
    fn a_narrower_set_from_the_same_instance_is_adopted() {
        let mut desired = roots(5, &["/", "/Volumes/vm"]);
        let mut owner = "A".to_string();
        adopt(&mut desired, &mut owner, "A", Some(roots(6, &["/"])));
        assert_eq!(desired.paths, vec!["/"]);
        adopt(
            &mut desired,
            &mut owner,
            "A",
            Some(roots(5, &["/", "/Volumes/vm"])),
        );
        assert_eq!(
            desired.version, 6,
            "a late message must not undo the newer set"
        );
    }

    /// A launch that is gone is remembered, and a message from it is refused before anything (the
    /// menu, the roots or the liveness) is touched.
    #[test]
    fn a_retired_launch_stays_retired() {
        retire("retired-test-instance");
        assert!(is_retired("retired-test-instance"));
        assert!(!is_retired("another-instance"));
        assert!(!is_retired(""), "an empty instance is not a launch");
    }

    /// A process cannot relaunch under the same pid while it is running: a second instance with the
    /// same pid and a bigger stamp is a forged stamp, and it is refused even when the pid really does
    /// belong to the host app.
    #[test]
    fn a_forged_stamp_for_a_running_pid_is_refused() {
        let pid = std::process::id();
        let current = format!("{pid}-11000");
        let forged = format!("{pid}-12000");
        assert!(admit("", &current, Some(true), false));
        assert!(
            !admit(&current, &forged, Some(true), false),
            "the same pid cannot come back with a newer stamp while it is alive"
        );
        assert!(admit(&current, &current, Some(true), false));
    }

    /// The recovery path: a takeover whose sender went quiet must not keep the app out. After a
    /// silence the running app is admitted again even though its stamp is older.
    #[test]
    fn a_silent_owner_yields_to_the_running_app() {
        let pid = std::process::id();
        let running = format!("{pid}-23000");
        // pid 1 is alive but has never spoken again: a phantom owner.
        let phantom = "1-24000".to_string();
        assert!(admit("", &phantom, Some(true), false));
        assert!(
            !admit(&phantom, &running, Some(true), false),
            "while the phantom keeps talking the app stays out"
        );
        assert!(
            admit(&phantom, &running, Some(true), true),
            "after a silence the app takes the extension back"
        );
    }

    /// A reused pid: the old process is gone but its number now belongs to the next launch. It can
    /// only be accepted once the pid has been silent long enough to be gone.
    #[test]
    fn a_reused_pid_wins_only_after_a_silence() {
        let pid = std::process::id();
        let current = format!("{pid}-21000");
        let restarted = format!("{pid}-22000");
        assert!(admit("", &current, Some(true), false));
        assert!(
            !admit(&current, &restarted, Some(true), false),
            "while the pid is talking, a bigger stamp is forged"
        );
        assert!(
            admit(&current, &restarted, Some(true), true),
            "after a silence the pid may have been reused by the next launch"
        );
    }

    /// A genuine restart is a new process: a verified, newer launch with a different pid takes over,
    /// and the previous launch is not retired — a live launch is never banned on one message.
    #[test]
    fn a_verified_newer_launch_with_a_new_pid_takes_over() {
        let pid = std::process::id();
        let current = format!("{pid}-13000");
        // pid 1 is always alive; its identity is passed in so the test does not depend on AppKit.
        let newcomer = "1-14000".to_string();
        assert!(admit("", &current, Some(true), false));
        assert!(admit(&current, &newcomer, Some(true), false));
        assert!(
            !is_retired(&current),
            "a live launch that was superseded keeps its recovery chance"
        );
        assert!(
            !admit(&newcomer, &current, Some(true), false),
            "the superseded launch is older and stays out while the new one runs"
        );
    }

    /// Any local process can post on the channel. With the app still running, an unverified or
    /// foreign claimant must not take the extension, whatever its stamp says.
    #[test]
    fn an_unverified_claimant_cannot_displace_a_live_incumbent() {
        let pid = std::process::id();
        let current = format!("{pid}-15000");
        let newcomer = "1-16000".to_string();
        assert!(admit("", &current, Some(true), false));
        assert!(
            !admit(&current, &newcomer, None, false),
            "unverified is not enough while the app is alive"
        );
        assert!(
            !admit(&current, &newcomer, Some(false), false),
            "another bundle's process is refused"
        );
    }

    /// A malformed instance is refused outright: it cannot be ordered against a real launch, and
    /// accepting it as the first owner would let it keep the extension forever.
    #[test]
    fn a_malformed_instance_is_refused_and_a_real_one_is_admitted() {
        for invalid in ["garbage", "", "0-1000", "notanumber-1000", "4242-notatime"] {
            assert!(
                !admit("", invalid, None, false),
                "{invalid:?} must not become the owner"
            );
        }
        let live = format!("{}-17000", std::process::id());
        assert!(
            admit("", &live, Some(true), false),
            "a valid launch is admitted after a refusal"
        );
    }

    /// A dead incumbent yields even to an older timestamp, so a clock that moved backwards cannot
    /// leave a dead launch in charge.
    #[test]
    fn a_dead_incumbent_yields_to_a_live_launch() {
        let live = format!("{}-18000", std::process::id());
        assert!(admit("999999-51000", &live, Some(true), false));
    }

    /// The two orders the review found: A → B → a late A, and quit A → a late A. Both must refuse
    /// the dead launch, and B must stay admitted.
    #[test]
    fn a_superseded_or_quit_launch_cannot_come_back() {
        let pid = std::process::id();
        let a = format!("{pid}-19000");
        let b = "1-20000".to_string();
        assert!(admit("", &a, Some(true), false));
        assert!(admit(&a, &b, Some(true), false), "a new launch is admitted");
        assert!(
            !admit(&b, &a, Some(true), false),
            "the late message is refused"
        );
        assert!(
            admit(&b, &b, Some(true), false),
            "the current launch is admitted"
        );

        // Retirement itself is final (a dead launch, or an explicit decision by a test).
        retire(&b);
        assert!(
            !admit(&b, &b, Some(true), false),
            "a retired launch cannot revive itself"
        );
    }
}
