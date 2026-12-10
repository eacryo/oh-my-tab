use objc2::runtime::AnyObject;
use objc2::{class, msg_send, sel};
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use crate::app_identity::{resolve_app_identity, AppIdentity};
use crate::config::CONFIG;
use crate::ffi::{
    kCFBooleanFalse, kCFBooleanTrue, AXError, AXUIElementCopyAttributeValue,
    AXUIElementCopyMultipleAttributeValues, AXUIElementCreateApplication, AXUIElementGetTypeID,
    AXUIElementPerformAction, AXUIElementRef, AXUIElementSetAttributeValue,
    AXUIElementSetMessagingTimeout, AXValueGetType, AXValueGetTypeID, AXValueGetValue,
    CFArrayCreate, CFArrayGetCount, CFArrayGetTypeID, CFArrayGetValueAtIndex, CFBooleanGetTypeID,
    CFBooleanGetValue, CFDictionaryGetValue, CFGetTypeID, CFNumberGetValue, CFRelease, CFRetain,
    CFStringCreateWithCString, CFStringGetCString, CGDisplayBounds, CGGetActiveDisplayList,
    CGWindowListCopyWindowInfo, K_AX_CANNOT_COMPLETE, K_AX_INVALID_UI_ELEMENT, K_AX_SUCCESS,
};
#[cfg(test)]
use crate::hash::fnv1a64_hex;
use crate::icon_cache::{check_cache_for_identity, extraction_known_missing};
use crate::skylight;
use crate::{log_debug, log_info};

mod collect;
pub(crate) mod hidden_apps;
pub(crate) mod last_window;
mod raise;
mod raise_diagnostics;
mod raiser;
#[path = "window_collector/skylight.rs"]
mod space_membership;
mod space_state_probe;
mod window_state;
// The parent no longer calls collect directly; the glob is test-only.
#[cfg(test)]
use collect::*;
use raise::*;
pub(crate) use raise_diagnostics::{
    classify_terminal, exact_delivery_observed, focus_action_allowed, focus_notification_delivery,
    position_reached, retry_click_allowed, ActivationApi, ActivationApiRequest, DeliveryOwnership,
    PendingDelivery, Terminal, TerminalEvidence,
};
use raiser::*;
pub(crate) use space_state_probe::{run as run_space_state_probe, ProbeMode};
pub(crate) use window_state::{ax_app_hidden_tag, StateSource, WindowStateEvidence};
// Entry points exposed to the rest of the crate (implemented in the child modules).
pub(crate) use collect::{
    collect_windows, collect_windows_for_dock_preview, collect_windows_for_pid,
    collect_windows_with_frontmost_bump, switchable_capture_window_for_pid, CollectionPass,
};
pub(crate) use raise::activate_pid_with_api;
pub(crate) use raise::{
    activate_pid, ax_window_cgwid, cf_string_new, clear_ax_window_cache_for_pid,
    clear_ax_window_cache_for_window, close_ax_window, focused_window_cgwid,
    force_terminate_application_verified, forget_non_normal_window, hide_application,
    hide_application_verified, raise_window_fast, set_ax_minimized, set_ax_minimized_with_identity,
    terminate_application, terminate_application_verified,
};
pub(crate) use raiser::{
    begin_raise, focused_window_event, note_focused_window, raise_delivery_event_is_user_move,
    raise_delivery_moved_except_after, raise_delivery_moved_to_includes_after,
    raise_delivery_moved_to_window, raise_delivery_observed,
    raise_delivery_target_focused_after_window_since, raise_delivery_user_moved,
    raise_intent_current, supersede_raise_intent,
};
pub(crate) use raiser::{
    cf_to_rust_string, get_ax_windows_for_pid, get_ax_windows_for_pid_fresh, handle_ax_raise_main,
    prepare_window_ax_element, raise_cached_window_ax_now, raise_window_ax_async,
    AxWindowStateScan,
};
static SLPS_GET_PROCESS_MISSING_LOGGED: AtomicBool = AtomicBool::new(false);
static SLPS_SET_FRONT_MISSING_LOGGED: AtomicBool = AtomicBool::new(false);
static SLPS_POST_EVENT_MISSING_LOGGED: AtomicBool = AtomicBool::new(false);

fn log_missing_slps_symbol(logged: &AtomicBool, message: &str) {
    if !logged.swap(true, Ordering::Relaxed) {
        log_info!("{}", message);
    }
}

/// The set of (pid, icon-cache key) pairs whose `[collect] icon miss` line was already
/// printed -- one line per identity per process (rationale at the call site). Bounded by the
/// number of distinct apps seen, so it cannot grow without limit.
static ICON_MISS_LOGGED: LazyLock<Mutex<HashSet<(i32, String)>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

/// True on the first sighting of this (pid, key) (rate-limit pass); with no identity
/// available the line is never limited, keeping it visible.
fn icon_miss_unlogged(pid: i32, key: Option<&str>) -> bool {
    let Some(key) = key else {
        return true;
    };
    ICON_MISS_LOGGED
        .lock()
        .unwrap()
        .insert((pid, key.to_string()))
}

#[derive(Debug, Clone, PartialEq)]
pub struct WindowInfo {
    pub pid: i32,
    pub window_id: u32, // CGWindowID, used for exact raise (SLPS) and pairing
    pub app_name: String,
    pub window_title: String,
    pub icon_path: Option<String>,
    pub is_active: bool,
    pub minimized: bool,  // minimized (collected only when show_minimized is on)
    pub app_hidden: bool, // app hidden with Command+H
    // Native macOS fullscreen (AXFullScreen flag, a fullscreen-type Space, or display-filling
    // bounds). Presentation-only: drives the thumbnail's corner badge; raise and activation logic
    // never read it.
    pub fullscreen: bool,
    // The window lives on another macOS desktop (Space), admitted by the "show other desktops"
    // switch. Such a window usually has no AX element (the AX list is filtered by the current
    // Space), so its title is the CG window name; its physical state still comes from the
    // WindowServer row, which is why `state` travels with the card. Presentation-only, with two
    // consequences the raise and thumbnail paths do read: a capture is impossible off the current
    // desktop, and activation needs the Space switch that fronting the app performs.
    pub on_other_desktop: bool,
    // CG window bounds (x, y, w, h), used to locate the active window's screen. All zeros = unavailable.
    pub bounds: (f64, f64, f64, f64),
    // Per-field evidence for the three state flags above, published by `--e2e-state` so a scenario
    // can prove which plane decided a value. It carries the raw WindowServer row the card was
    // decoded from, so it is accepted and discarded with the collection result that produced it.
    pub(crate) state: WindowStateEvidence,
}

/// Window-level MRU timestamps, keyed by (pid, CGWindowID).
/// Each window is tracked independently — no app-level grouping.
/// Sorted by elapsed ascending — most recently used windows come first.
pub type MruMap = HashMap<(i32, u32), Instant>;

/// PID → last app activation time (via NSWorkspace notification).
/// Used only to seed a window the first time it enters the MRU map; existing windows
/// are never updated together when their app activates.
static LAST_ACTIVATED: std::sync::LazyLock<std::sync::Mutex<HashMap<i32, Instant>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

/// Called from the NSWorkspaceDidActivateApplicationNotification handler in main.rs.
/// Returns this activation's token so async focus queries can discard stale results.
pub fn note_app_activated(pid: i32) -> Instant {
    let activated_at = Instant::now();
    LAST_ACTIVATED.lock().unwrap().insert(pid, activated_at);
    activated_at
}

/// Whether an async activation query still belongs to the PID's latest activation.
pub fn app_activation_is_current(pid: i32, activated_at: Instant) -> bool {
    LAST_ACTIVATED.lock().unwrap().get(&pid).copied() == Some(activated_at)
}

/// Clear the activation seed on termination so PID reuse cannot inherit old process state.
pub fn note_app_terminated(pid: i32) {
    LAST_ACTIVATED.lock().unwrap().remove(&pid);
    raiser::clear_focused_window_event(pid);
}

/// Normalize one configured exclusion entry (a bundle identifier) for storage and comparison.
///
/// One rule for the loader, the settings page's add/remove, the matcher and the de-duplication:
/// surrounding whitespace is not part of an identifier. Case is folded only when comparing, so the
/// stored file keeps what the user wrote.
pub(crate) fn normalize_excluded_bundle(entry: &str) -> &str {
    entry.trim()
}

/// Whether `bundle_id` names an application on the switcher's exclusion list.
///
/// Fail-open by design: an empty list, an empty identifier, or an identifier that could not be
/// resolved excludes nothing. This is a display filter, not the clipboard's privacy gate, so an
/// application that cannot be identified must keep its cards instead of silently disappearing.
pub(crate) fn excluded_app_matches(excluded: &[String], bundle_id: Option<&str>) -> bool {
    let Some(bundle_id) = bundle_id else {
        return false;
    };
    let bundle_id = bundle_id.trim();
    if bundle_id.is_empty() || excluded.is_empty() {
        return false;
    }
    excluded
        .iter()
        .any(|entry| normalize_excluded_bundle(entry).eq_ignore_ascii_case(bundle_id))
}

/// Activate the most recently activated still-running application that is neither this one nor the
/// one already in front, for the `app.previous` binding. Returns whether anything was activated.
///
/// Candidates come from the activation notifications this process has observed, so an application
/// activated before this launch is not a candidate and the binding does nothing rather than picking
/// an arbitrary app. Accessory and background-only processes (menu-bar items, agents) are skipped:
/// activating one would leave the user looking at the same screen.
pub(crate) fn activate_previous_app() -> bool {
    let own_pid = std::process::id() as i32;
    let frontmost = unsafe {
        let workspace: *mut AnyObject = msg_send![class!(NSWorkspace), sharedWorkspace];
        let app: *mut AnyObject = msg_send![workspace, frontmostApplication];
        if app.is_null() {
            0
        } else {
            let pid: i32 = msg_send![app, processIdentifier];
            pid
        }
    };
    // Snapshot and sort while holding the lock, then release it: activation synchronously posts the
    // notifications that write this same map.
    let candidates: Vec<i32> = {
        let Ok(map) = LAST_ACTIVATED.lock() else {
            return false;
        };
        let mut entries: Vec<(i32, Instant)> = map.iter().map(|(pid, at)| (*pid, *at)).collect();
        entries.sort_by_key(|(_, at)| std::cmp::Reverse(*at));
        entries.into_iter().map(|(pid, _)| pid).collect()
    };
    let Some(pid) = previous_app_candidate(&candidates, own_pid, frontmost, is_regular_running_app)
    else {
        log_debug!("[keybind] previous app: no candidate");
        return false;
    };
    if raise::activate_pid(pid) {
        log_debug!("[keybind] activated previous app: pid={}", pid);
        return true;
    }
    false
}

/// The first candidate that is worth activating: not this app, not the app already in front (the
/// most recent activation almost always is, and activating it again would do nothing), and a
/// regular application. Pure, so the ordering rules are testable.
fn previous_app_candidate(
    candidates: &[i32],
    own_pid: i32,
    frontmost_pid: i32,
    is_regular: impl Fn(i32) -> bool,
) -> Option<i32> {
    candidates
        .iter()
        .copied()
        .find(|pid| *pid != own_pid && *pid != frontmost_pid && is_regular(*pid))
}

/// Whether a pid is a Dock-visible ("regular") running application.
fn is_regular_running_app(pid: i32) -> bool {
    unsafe {
        let app: *mut AnyObject = msg_send![
            class!(NSRunningApplication),
            runningApplicationWithProcessIdentifier: pid
        ];
        if app.is_null() {
            return false;
        }
        let policy: isize = msg_send![app, activationPolicy];
        // NSApplicationActivationPolicyRegular = 0.
        policy == 0
    }
}

/// Bump the MRU timestamp of a specific window to now. Called from three paths:
/// 1. Window selected inside oh-my-tab (on_cmd_released / card_mouse_down / KEY_RETURN)
/// 2. NSWorkspace activation notification → on_app_activated resolves the focused
///    window on a background thread, then calls this on the main thread — this is how
///    external focus switches (system Cmd+Tab, Dock clicks) feed into window ordering.
pub fn bump_window_mru(mru: &mut MruMap, pid: i32, cgwid: u32) {
    if cgwid != 0 {
        mru.insert((pid, cgwid), Instant::now());
    }
}

/// Pure window-level MRU sort: ascending by last-activation time (most recent first);
/// windows without an MRU record fall back to 999s (treated as very old, sorted last).
/// Pure — `now` is supplied by the caller, so tests can inject a fixed clock.
pub(crate) fn sort_windows_by_mru(windows: &mut [WindowInfo], mru: &MruMap, now: Instant) {
    let age = |pid: i32, wid: u32| {
        mru.get(&(pid, wid))
            .map(|t| now.saturating_duration_since(*t))
            .unwrap_or(std::time::Duration::from_secs(999))
    };
    windows.sort_by_key(|a| age(a.pid, a.window_id));
}

/// The WindowServer-observation set, extracted from an already-enumerated CG window list.
///
/// This is the rule `window_server_candidates` applies, split out so a collection pass can reuse
/// the snapshot it already enumerated instead of making the apply stage enumerate again on the
/// main thread. It is deliberately NOT the display list: observation covers every layer-0 window
/// of a live PID, including ones the admission rules would filter out of the switcher.
///
/// There is no containment relation with the display list in either direction.
///
/// The per-window rule. `layer` is the value the caller read (999 when absent, matching the
/// readers' default). Notably this does NOT look at alpha: a fully transparent layer-0 window is
/// still subscribed, because a window can become visible without being re-enumerated. The display
/// list does filter alpha, so the two sets differ by exactly such windows -- a difference the
/// tests pin, and the reason no containment relation between them may be assumed.
fn admits_subscription(layer: i32, pid: i32, window_id: u32) -> bool {
    layer == 0 && pid > 0 && window_id != 0
}

/// Fold the per-window fields of a CG enumeration into the subscription set.
///
/// Split out from the CFArray walk so the whole production rule -- predicate, dedup key, first-
/// occurrence-wins -- is one function the tests can drive with plain tuples. The CF walk below
/// only reads the fields and delegates here; there is no second copy of the rule to drift.
fn fold_subscriptions<I>(rows: I) -> Vec<(u32, i32)>
where
    I: IntoIterator<Item = (i32, i32, u32)>,
{
    let mut candidates = Vec::new();
    let mut seen = HashSet::new();
    for (layer, pid, window_id) in rows {
        if admits_subscription(layer, pid, window_id) && seen.insert((window_id, pid)) {
            candidates.push((window_id, pid));
        }
    }
    candidates
}

/// Safety: `array` must be a live CFArray of CG window dictionaries.
pub(crate) unsafe fn subscriptions_from_cg_list(array: *const c_void) -> Vec<(u32, i32)> {
    let count = CFArrayGetCount(array);
    let mut rows = Vec::with_capacity(count.max(0) as usize);
    for i in 0..count {
        let dict = CFArrayGetValueAtIndex(array, i);
        if dict.is_null() {
            continue;
        }
        rows.push((
            cf_dict_get_i32(dict, CgKey::Layer).unwrap_or(999),
            cf_dict_get_i32(dict, CgKey::OwnerPid).unwrap_or(-1),
            cf_dict_get_u32(dict, CgKey::Number).unwrap_or(0),
        ));
    }
    fold_subscriptions(rows)
}

/// Enumerate every layer-0 CG window for WindowServer focus observation.
/// This is not the display list: AX still decides what is shown, while observation conservatively
/// covers every owner PID.
pub(crate) fn window_server_candidates() -> Vec<(u32, i32)> {
    window_server_candidates_checked().unwrap_or_default()
}

/// The subscription set, distinguishing "no candidates" from "could not enumerate".
///
/// `None` means the CG enumeration failed: the caller must keep whatever subscriptions it
/// already had. `Some(vec![])` means the enumeration succeeded and found nothing, which is a
/// legitimate instruction to clear them. The plain `window_server_candidates` cannot express
/// that difference, so a caller that must not clear on failure uses this one.
pub(crate) fn window_server_candidates_checked() -> Option<Vec<(u32, i32)>> {
    unsafe {
        let array = CGWindowListCopyWindowInfo(K_C_G_WINDOW_LIST_OPTION_ALL, 0);
        if array.is_null() {
            return None;
        }
        let candidates = subscriptions_from_cg_list(array);
        CFRelease(array);
        Some(candidates)
    }
}

/// Get visible ordinary windows and their public bounds in the current Space for the
/// thumbnail Show Desktop geometry probe. This avoids AX and main-thread UI state.
pub(crate) fn ordinary_onscreen_window_bounds() -> Vec<(u32, (f64, f64, f64, f64))> {
    const ON_SCREEN_ONLY: u32 = 1 << 0;
    const EXCLUDE_DESKTOP_ELEMENTS: u32 = 1 << 4;

    unsafe {
        let array = CGWindowListCopyWindowInfo(ON_SCREEN_ONLY | EXCLUDE_DESKTOP_ELEMENTS, 0);
        if array.is_null() {
            return Vec::new();
        }
        let own_pid = std::process::id() as i32;
        let count = CFArrayGetCount(array);
        let mut windows = Vec::new();
        for i in 0..count {
            let dict = CFArrayGetValueAtIndex(array, i);
            if dict.is_null()
                || cf_dict_get_i32(dict, CgKey::Layer).unwrap_or(999) != 0
                || cf_dict_get_i32(dict, CgKey::OwnerPid).unwrap_or(-1) == own_pid
                || cf_dict_get_f64(dict, CgKey::Alpha).unwrap_or(0.0) <= 0.0
                || !cf_dict_get_bool(dict, CgKey::IsOnscreen).unwrap_or(false)
            {
                continue;
            }
            let window_id = cf_dict_get_u32(dict, CgKey::Number).unwrap_or(0);
            let bounds = cf_dict_get_bounds(dict, CgKey::Bounds).unwrap_or_default();
            if window_id == 0 || bounds.2 < 160.0 || bounds.3 < 120.0 {
                continue;
            }
            windows.push((window_id, bounds));
        }
        CFRelease(array);
        windows.sort_by(|(_, a), (_, b)| {
            (b.2 * b.3)
                .partial_cmp(&(a.2 * a.3))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        windows.truncate(3);
        windows
    }
}

/// The first visible ordinary window below `anchor_wid` in the WindowServer's front-to-back order,
/// excluding this process. This is visual evidence, not activation-history inference: a settings
/// window that is fronted over application A can use it to remember which exact window was directly
/// underneath before a transient third application was raised.
pub(crate) fn first_regular_window_below(anchor_wid: u32, own_pid: i32) -> Option<(i32, u32)> {
    const ON_SCREEN_ONLY: u32 = 1 << 0;
    if anchor_wid == 0 {
        return None;
    }
    unsafe {
        let array = CGWindowListCopyWindowInfo(ON_SCREEN_ONLY, 0);
        if array.is_null() {
            return None;
        }
        let mut anchor_seen = false;
        let mut answer = None;
        let count = CFArrayGetCount(array);
        for i in 0..count {
            let dict = CFArrayGetValueAtIndex(array, i);
            if dict.is_null() {
                continue;
            }
            let window_id = cf_dict_get_u32(dict, CgKey::Number).unwrap_or(0);
            if window_id == anchor_wid {
                anchor_seen = true;
                continue;
            }
            if !anchor_seen {
                continue;
            }
            let pid = cf_dict_get_i32(dict, CgKey::OwnerPid).unwrap_or(-1);
            let bounds = cf_dict_get_bounds(dict, CgKey::Bounds).unwrap_or_default();
            if pid <= 0
                || pid == own_pid
                || window_id == 0
                || cf_dict_get_i32(dict, CgKey::Layer).unwrap_or(999) != 0
                || cf_dict_get_f64(dict, CgKey::Alpha).unwrap_or(0.0) <= 0.0
                || !cf_dict_get_bool(dict, CgKey::IsOnscreen).unwrap_or(false)
                || bounds.2 <= 0.0
                || bounds.3 <= 0.0
                || !is_regular_running_app(pid)
            {
                continue;
            }
            answer = Some((pid, window_id));
            break;
        }
        CFRelease(array);
        answer
    }
}

/// Verify one already-identified window as a visible ordinary layer-0 window of `pid`.
///
/// This is the input-hot-path counterpart of `visible_ordinary_window_ids_for_pid`: the Dock click
/// probe cannot afford to enumerate every on-screen window, but it can afford the WindowServer's
/// single-window query. `None` means the query itself failed; `Some(false)` is a successful answer
/// that the window is absent or no longer visible/ordinary/owned by that process.
pub(crate) fn visible_ordinary_window_now(pid: i32, window_id: u32) -> Option<bool> {
    if pid <= 0 || window_id == 0 {
        return Some(false);
    }
    unsafe {
        let array =
            CGWindowListCopyWindowInfo(K_C_G_WINDOW_LIST_OPTION_INCLUDING_WINDOW, window_id);
        if array.is_null() {
            return None;
        }
        let answer = if CFArrayGetCount(array) <= 0 {
            Some(false)
        } else {
            let dict = CFArrayGetValueAtIndex(array, 0);
            if dict.is_null() {
                None
            } else {
                let bounds = cf_dict_get_bounds(dict, CgKey::Bounds).unwrap_or_default();
                Some(
                    cf_dict_get_u32(dict, CgKey::Number).unwrap_or(0) == window_id
                        && cf_dict_get_i32(dict, CgKey::OwnerPid).unwrap_or(-1) == pid
                        && cf_dict_get_i32(dict, CgKey::Layer).unwrap_or(999) == 0
                        && cf_dict_get_f64(dict, CgKey::Alpha).unwrap_or(0.0) > 0.0
                        && cf_dict_get_bool(dict, CgKey::IsOnscreen).unwrap_or(false)
                        && bounds.2 > 0.0
                        && bounds.3 > 0.0,
                )
            }
        };
        CFRelease(array);
        answer
    }
}

/// Enumerate the target process's visible ordinary layer-0 windows for the Dock click toggle.
///
/// `None` means the CG enumeration itself failed; `Some(vec![])` is a successful empty answer.
/// This deliberately has no minimum size and keeps every match: unlike the Show Desktop probe,
/// a small utility window is still a window the user can see.
pub(crate) fn visible_ordinary_window_ids_for_pid(pid: i32) -> Option<Vec<u32>> {
    const ON_SCREEN_ONLY: u32 = 1 << 0;
    const EXCLUDE_DESKTOP_ELEMENTS: u32 = 1 << 4;
    unsafe {
        let array = CGWindowListCopyWindowInfo(ON_SCREEN_ONLY | EXCLUDE_DESKTOP_ELEMENTS, 0);
        if array.is_null() {
            return None;
        }
        let count = CFArrayGetCount(array);
        let mut windows = Vec::new();
        for i in 0..count {
            let dict = CFArrayGetValueAtIndex(array, i);
            if dict.is_null()
                || cf_dict_get_i32(dict, CgKey::OwnerPid).unwrap_or(-1) != pid
                || cf_dict_get_i32(dict, CgKey::Layer).unwrap_or(999) != 0
                || cf_dict_get_f64(dict, CgKey::Alpha).unwrap_or(0.0) <= 0.0
                || !cf_dict_get_bool(dict, CgKey::IsOnscreen).unwrap_or(false)
            {
                continue;
            }
            let window_id = cf_dict_get_u32(dict, CgKey::Number).unwrap_or(0);
            let bounds = cf_dict_get_bounds(dict, CgKey::Bounds).unwrap_or_default();
            if window_id != 0 && bounds.2 > 0.0 && bounds.3 > 0.0 {
                windows.push(window_id);
            }
        }
        CFRelease(array);
        Some(windows)
    }
}

/// Resolve an unindexed window's owner PID from a fresh CG snapshot when the subscription index
/// cannot answer it.
pub(crate) fn owner_pid_for_cgwid(window_id: u32) -> Option<i32> {
    window_server_candidates()
        .into_iter()
        .find_map(|(candidate, pid)| (candidate == window_id).then_some(pid))
}

/// One window's public CG bounds, this process's own windows included.
///
/// The thumbnail capture path reads it at capture time, because which capture entry point to use
/// depends on whether the window lies inside the display set, and the bounds include the part that
/// lies outside every display -- that part is what a full-window capture must recover.
/// `ordinary_onscreen_window_bounds` cannot answer this: it drops our own windows (the switcher must
/// not offer itself) and keeps only the three largest, which the off-screen capture smoke also
/// cannot use for the window it owns.
pub(crate) fn window_public_bounds(window_id: u32) -> Option<(f64, f64, f64, f64)> {
    unsafe {
        let array =
            CGWindowListCopyWindowInfo(K_C_G_WINDOW_LIST_OPTION_INCLUDING_WINDOW, window_id);
        if array.is_null() {
            return None;
        }
        let count = CFArrayGetCount(array);
        let bounds = if count > 0 {
            let dict = CFArrayGetValueAtIndex(array, 0);
            if dict.is_null() {
                None
            } else {
                cf_dict_get_bounds(dict, CgKey::Bounds)
            }
        } else {
            None
        };
        CFRelease(array);
        bounds
    }
}

/// Prune MRU entries not in the live window set (prevents CGWindowID-reuse inheriting a dead
/// timestamp); returns how many were dropped.
///
/// Only a pid whose authoritative AX window list was read completely this pass (`confirmed_pids`)
/// can support "the window is absent, so it is gone". For every other process -- an AX failure, a
/// partial recovery, a hidden app the policy did not query, or an app with no CG row at all -- a
/// missing key is not proof, so its history survives until a pass that can actually ask the app.
fn prune_mru(
    mru: &mut MruMap,
    live_set: &HashSet<(i32, u32)>,
    confirmed_pids: &HashSet<i32>,
) -> usize {
    let before = mru.len();
    mru.retain(|&(pid, window_id), _| {
        live_set.contains(&(pid, window_id)) || !confirmed_pids.contains(&pid)
    });
    before - mru.len()
}

/// Remove every window MRU for a process; termination calls this to immediately prevent
/// PID/CGWindowID reuse from inheriting stale timestamps.
pub fn remove_pid_mru(mru: &mut MruMap, pid: i32) -> usize {
    let before = mru.len();
    mru.retain(|(entry_pid, _), _| *entry_pid != pid);
    before - mru.len()
}

/// Initialize a new window once: prefer the app's latest activation time, otherwise use
/// ancient; the order offset only stabilizes windows first seen in the same batch. `or_insert`
/// is what prevents existing sibling windows from riding an app activation.
fn initialize_window_mru(
    mru: &mut MruMap,
    pid: i32,
    cgwid: u32,
    app_activated_at: Option<Instant>,
    ancient_base: Instant,
    insertion_order: u32,
) {
    let base = app_activated_at.unwrap_or(ancient_base);
    let ordered_ts = base
        .checked_sub(Duration::from_millis(insertion_order as u64))
        .unwrap_or(base);
    mru.entry((pid, cgwid)).or_insert(ordered_ts);
}

/// If the AX focused query fails, fallback is restricted to the system-reported frontmost
/// app rather than accidentally bumping the first item in the global CG list.
fn frontmost_fallback(windows: &[WindowInfo], front_pid: Option<i32>) -> Option<(i32, u32)> {
    let pid = front_pid?;
    windows
        .iter()
        .find(|w| w.pid == pid && !w.minimized)
        .map(|w| (w.pid, w.window_id))
}

/// Seed the MRU from the front-to-back window order at startup (same-app windows grouped,
/// app-level order = the CG front-to-back order).
///
/// **Important (load-bearing): this order is only a startup placeholder and is NOT
/// guaranteed to match the native Cmd+Tab order.** macOS exposes no public API for the
/// switcher's app MRU, and the CG z-order reflects "window created / clicked-raised"
/// history rather than app-activation order -- verified: activating an app (Cmd+Tab / Dock)
/// does NOT reorder the z-order (Ghostty/Edge stayed deep in the z-order after activation).
/// So this is just a plausible initial order we impose, ensuring: 1) same-app windows are
/// grouped; 2) the order is stable and reproducible; 3) everything sorts ahead of the 999s
/// fallback. The precise order is corrected live by the activation notifications (MRU bumps)
/// once the app is running. To exactly restore the pre-restart order, the MRU would need to
/// be persisted to disk (see the clipboard-history persistence pattern), not seeded.
pub fn seed_mru_from_system_order() -> MruMap {
    unsafe {
        let array = CGWindowListCopyWindowInfo(K_C_G_WINDOW_LIST_OPTION_ALL, 0);
        if array.is_null() {
            return MruMap::new();
        }
        let count = CFArrayGetCount(array);
        let now = Instant::now();
        // App first-appearance order (front-to-back) + each app's windows in CG order.
        // ONLY on-screen windows rank: invisible/minimized/other-Space windows interleave
        // in the z-order and skew the app ranking (Clash Verge used to rank high thanks
        // to its off-screen windows).
        let mut app_order: Vec<i32> = Vec::new();
        let mut app_windows: HashMap<i32, Vec<u32>> = HashMap::new();
        let mut app_names: HashMap<i32, String> = HashMap::new();
        for i in 0..count {
            let dict = CFArrayGetValueAtIndex(array, i);
            if dict.is_null() {
                continue;
            }
            let layer = cf_dict_get_i32(dict, CgKey::Layer).unwrap_or(999);
            if layer != 0 {
                continue;
            }
            let onscreen = cf_dict_get_bool(dict, CgKey::IsOnscreen).unwrap_or(false);
            if !onscreen {
                continue;
            }
            let pid = cf_dict_get_i32(dict, CgKey::OwnerPid).unwrap_or(-1);
            if pid <= 0 {
                continue;
            }
            let owner_name = cf_dict_get_string(dict, CgKey::OwnerName).unwrap_or_default();
            if owner_name.is_empty() || owner_name == "Dock" {
                continue;
            }
            if !app_order.contains(&pid) {
                app_order.push(pid);
                app_names.insert(pid, owner_name);
            }
            let cgwid = cf_dict_get_u32(dict, CgKey::Number).unwrap_or(0);
            let list = app_windows.entry(pid).or_default();
            if cgwid != 0 && !list.contains(&cgwid) {
                list.push(cgwid);
            }
        }
        // Print the startup PLACEHOLDER order (front-to-back, app-grouped). This is only an
        // approximation, NOT the native Cmd+Tab order (activation does not reorder the
        // z-order; see the fn doc) -- printed for cross-checking and debugging.
        log_debug!("[seed] startup placeholder window order (front-to-back, on-screen only):");
        for pid in &app_order {
            let wins = app_windows.get(pid).map(|v| v.as_slice()).unwrap_or(&[]);
            let names: Vec<String> = wins.iter().map(|w| w.to_string()).collect();
            log_debug!(
                "  pid={} app=\"{}\" windows=[{}]",
                pid,
                app_names.get(pid).map(|s| s.as_str()).unwrap_or("?"),
                names.join(", ")
            );
        }
        seed_timestamps(&app_order, &app_windows, now)
    }
}

/// Pure logic: assign each window a monotonically increasing "age" in display order
/// (app-grouped + per-app CG order), so sort_windows_by_mru (ascending age) emits that
/// order; all < 1s, still ahead of the 999s fallback. Pure -- `now` is injected by tests.
fn seed_timestamps(
    app_order: &[i32],
    app_windows: &HashMap<i32, Vec<u32>>,
    now: Instant,
) -> MruMap {
    let mut mru = MruMap::new();
    let mut step: u64 = 0;
    for pid in app_order {
        if let Some(wins) = app_windows.get(pid) {
            for &cgwid in wins {
                let t = now - std::time::Duration::from_millis(step);
                mru.insert((*pid, cgwid), t);
                step += 1;
            }
        }
    }
    mru
}

// Enumeration constants: All (0) includes off-screen windows (orderOut'd dialogs /
// minimized / other Spaces); collection always uses it -- whether an off-screen window
// shows is decided by AX semantics (see collect_windows' filter comments).
const K_C_G_WINDOW_LIST_OPTION_ALL: u32 = 0;
/// Ask about one specific window rather than listing every window.
const K_C_G_WINDOW_LIST_OPTION_INCLUDING_WINDOW: u32 = 1 << 3;

/// The WindowServer's current CGWindowLayer for one window, or `None` when it does not report that
/// window as on screen.
///
/// A collection pass reads the whole CG list *before* its AX phase, so a window created in between
/// is AX-visible and missing from that pass's list for exactly that pass. Asking about the window
/// itself answers the question that matters -- how the WindowServer classifies it -- instead of
/// reading "absent from the earlier list" as "orderOut'd window", which is how a floating
/// media-viewer window (layer 101) got admitted as a switcher card.
fn window_layer_now(cgwid: u32) -> Option<i32> {
    if cgwid == 0 {
        return None;
    }
    let array =
        unsafe { CGWindowListCopyWindowInfo(K_C_G_WINDOW_LIST_OPTION_INCLUDING_WINDOW, cgwid) };
    if array.is_null() {
        return None;
    }
    let layer = unsafe {
        if CFArrayGetCount(array) <= 0 {
            None
        } else {
            let dict = CFArrayGetValueAtIndex(array, 0);
            if dict.is_null() {
                None
            } else {
                cf_dict_get_i32(dict, CgKey::Layer)
            }
        }
    };
    unsafe { CFRelease(array) };
    layer
}

/// Whether WindowServer currently reports this window as on screen, i.e. it is a window of the
/// active desktop.
///
/// The cross-desktop raise uses this as its settle signal: a window on another desktop reports
/// false, and the flag flips exactly when fronting its app switches the Space (measured on
/// macOS 26). Reading it per window keeps the wait tied to the fact being waited for rather than
/// to a fixed sleep.
pub(crate) fn window_is_onscreen_now(cgwid: u32) -> bool {
    // The targeted query lists only windows the WindowServer reports on screen, which is exactly
    // this question -- so it answers both "yes" and "no" on its own. Going through the presence
    // fallback would copy the whole window list on every "no", and the cross-desktop raise polls
    // this every 20 ms while the Space switches.
    matches!(targeted_presence(cgwid), Some((true, Some(true))))
}

/// The process that owns the window `cgwid`, if the WindowServer still lists it.
///
/// The owner pid is what the gesture exclusion test needs: the app a click actually landed in, which
/// is not always the app that owns the focused window (a click raises, and some panels never become
/// key). The targeted query only answers for a window on screen, which is the only kind a click can
/// land in; an off-screen window answers `None` here, and that stays "unreadable, never no app" --
/// `window_presence_now` is the one that reaches off-screen windows through the full list.
pub(crate) fn owner_pid_for_window_now(cgwid: u32) -> Option<i32> {
    if cgwid == 0 {
        return None;
    }
    let array =
        unsafe { CGWindowListCopyWindowInfo(K_C_G_WINDOW_LIST_OPTION_INCLUDING_WINDOW, cgwid) };
    if array.is_null() {
        return None;
    }
    let owner = unsafe {
        if CFArrayGetCount(array) <= 0 {
            None
        } else {
            let dict = CFArrayGetValueAtIndex(array, 0);
            if dict.is_null() {
                None
            } else {
                cf_dict_get_i32(dict, CgKey::OwnerPid).filter(|pid| *pid > 0)
            }
        }
    };
    unsafe { CFRelease(array) };
    owner
}

/// The window number of the frontmost layer-0 window on screen, if one can be read.
///
/// `CGWindowListCopyWindowInfo` returns the on-screen list front-to-back, so the first layer-0 entry
/// is the window the user actually sees on top. This is the evidence that separates "the window is in
/// front" from "its application calls it focused while it still sits behind".
pub(crate) fn frontmost_onscreen_window_now() -> Option<u32> {
    // The same options the snapshot collection uses: on-screen only, desktop elements excluded.
    const ON_SCREEN_ONLY: u32 = 1 << 0;
    const EXCLUDE_DESKTOP_ELEMENTS: u32 = 1 << 4;
    let array = unsafe { CGWindowListCopyWindowInfo(ON_SCREEN_ONLY | EXCLUDE_DESKTOP_ELEMENTS, 0) };
    if array.is_null() {
        return None;
    }
    let mut found = None;
    unsafe {
        for index in 0..CFArrayGetCount(array) {
            let dict = CFArrayGetValueAtIndex(array, index);
            if dict.is_null() {
                continue;
            }
            match cf_dict_get_u32(dict, CgKey::Layer) {
                Some(0) => {
                    found = cf_dict_get_u32(dict, CgKey::Number);
                    break;
                }
                Some(_) => continue,
                None => continue,
            }
        }
        CFRelease(array);
    }
    found
}

/// The on-screen flag of a window entry the queries above listed.
///
/// `kCGWindowIsOnscreen` is absent exactly when the window is not on screen (the key's contract, and
/// measured 2026-12-10: every sampled off-screen window omitted it), so a missing key decodes as "off
/// screen", never as "unknown". Answering "unknown" there left a hover peek alive over a window that
/// had just been minimized, because nothing ended it.
fn listed_on_screen(key: Option<bool>) -> Option<bool> {
    Some(key.unwrap_or(false))
}

/// Whether the WindowServer still lists this window, and whether it reports it on screen.
///
/// The two are different facts and the state decode reads both: a window that is simply not on
/// screen is a raise that has not landed yet, while a window the WindowServer no longer lists is
/// gone (its id may even have been recycled, which is why callers must also check the owner).
/// `None` when the query itself produced nothing (a null array); the inner `Option` is the window's
/// on-screen field, `None` when the entry carries none. "Could not read" stays distinct from "the
/// window is gone": only a query that *succeeded* while omitting the window proves destruction, and
/// treating a failed query as destruction is how a raise would report a window it failed to see.
///
/// The targeted query answers only for windows the WindowServer reports on screen. Measured
/// 2026-12-10 on this machine: it returned one entry for every on-screen window and no entry at all
/// for every sampled off-screen one (minimized, Command+H-hidden, other Spaces), which the full list
/// still carried -- with the on-screen key absent, as that key's contract says it is when the window
/// is not on screen. An empty targeted answer therefore is not destruction (reading it as one made
/// every click on an off-screen card die at its presence check,
/// `[dock-preview] activation check ... presence=Gone`), and the full list decides instead.
pub(crate) fn window_presence_now(cgwid: u32) -> Option<(bool, Option<bool>)> {
    if cgwid == 0 {
        return Some((false, None));
    }
    resolve_presence(targeted_presence(cgwid), || presence_from_full_list(cgwid))
}

/// The targeted answer: `Some((listed, on-screen))`, or `None` when the query itself failed.
fn targeted_presence(cgwid: u32) -> Option<(bool, Option<bool>)> {
    let array =
        unsafe { CGWindowListCopyWindowInfo(K_C_G_WINDOW_LIST_OPTION_INCLUDING_WINDOW, cgwid) };
    if array.is_null() {
        return None;
    }
    let answer = unsafe {
        if CFArrayGetCount(array) <= 0 {
            Some((false, None))
        } else {
            let dict = CFArrayGetValueAtIndex(array, 0);
            if dict.is_null() {
                Some((true, None))
            } else {
                Some((
                    true,
                    listed_on_screen(cf_dict_get_bool(dict, CgKey::IsOnscreen)),
                ))
            }
        }
    };
    unsafe { CFRelease(array) };
    answer
}

/// The full-list answer for one window: `Some((listed, on-screen))`, or `None` when the list itself
/// could not be read.
///
/// This is the only query that reaches an off-screen window, so it is what keeps "not on screen" and
/// "destroyed" apart. It costs one copy of the whole list, which is why it only runs when the
/// targeted query came back empty.
fn presence_from_full_list(cgwid: u32) -> Option<(bool, Option<bool>)> {
    unsafe {
        let array = CGWindowListCopyWindowInfo(K_C_G_WINDOW_LIST_OPTION_ALL, 0);
        if array.is_null() {
            return None;
        }
        let mut answer = Some((false, None));
        for index in 0..CFArrayGetCount(array) {
            let dict = CFArrayGetValueAtIndex(array, index);
            if dict.is_null() || cf_dict_get_u32(dict, CgKey::Number) != Some(cgwid) {
                continue;
            }
            answer = Some((
                true,
                listed_on_screen(cf_dict_get_bool(dict, CgKey::IsOnscreen)),
            ));
            break;
        }
        CFRelease(array);
        answer
    }
}

/// How the two answers combine. `full` is lazy: it copies the whole window list, so the on-screen
/// case must not pay for it.
fn resolve_presence(
    targeted: Option<(bool, Option<bool>)>,
    full: impl FnOnce() -> Option<(bool, Option<bool>)>,
) -> Option<(bool, Option<bool>)> {
    // A targeted query that could not run says nothing; a failed read is never destruction.
    match targeted? {
        // Listed by the targeted query, so its own entry carries the on-screen flag.
        (true, onscreen) => Some((true, onscreen)),
        // Omitted by the targeted query: only the full list can tell "off screen" from "gone".
        (false, _) => match full() {
            Some((true, onscreen)) => Some((true, onscreen)),
            // The list was read and did not carry the window: this is the one proven-destroyed arm.
            Some((false, _)) => Some((false, None)),
            None => None,
        },
    }
}

/// The layer that classifies an AX-only window: this pass's snapshot entry when it has one, else a
/// fresh query for that window alone.
///
/// The snapshot entry is preferred because it costs nothing; the query runs only for the windows
/// the snapshot lacks, which is exactly the case its absence cannot decide.
fn ax_only_layer_for_backfill(
    snapshot_layer: Option<i32>,
    query: impl FnOnce() -> Option<i32>,
) -> Option<i32> {
    snapshot_layer.or_else(query)
}

// AX types

/// A cached AX window element needs its own CF retain; wrap the raw pointer before sharing it
/// across the background collector and the serialized raiser thread.
#[derive(Clone, Copy)]
struct CachedAxElement(AXUIElementRef);
unsafe impl Send for CachedAxElement {}
unsafe impl Sync for CachedAxElement {}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct AxWindowCacheKey {
    pid: i32,
    process_start_time_us: u64,
    cgwid: u32,
}

/// `(process instance, cgwid) -> AXUIElement` cache. Normal raises reuse the element; only
/// stale elements trigger a fresh AXWindows enumeration. PID alone is not an identity because
/// macOS can recycle it.
static AX_WINDOW_CACHE: LazyLock<Mutex<HashMap<AxWindowCacheKey, CachedAxElement>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Clone)]
struct CachedAxSnapshot {
    process_start_time_us: Option<u64>,
    refreshed_at: Instant,
    windows: Vec<AxWindowInfo>,
}

/// AX semantic facts needed after pairing with the WindowServer snapshot.
/// A native tab bar: every tab of a window group is its own window, but only the SELECTED one
/// exposes the tab bar and the full tab-title list; background tab windows do not. That
/// asymmetry is what identifies "these windows are one tab group" (see collect::fold_tab_group).
#[derive(Clone, Debug)]
struct TabGroupInfo {
    /// Tab titles, in tab-bar order.
    titles: Vec<String>,
}

/// The AX role/subrole answers what a surface is; WindowServer layer and bounds answer where
/// it is and whether a custom root is substantial enough to be a switch destination.
#[derive(Clone, Debug)]
struct AxWindowInfo {
    cgwid: u32,
    title: String,
    minimized: bool,
    /// True when the minimized read itself failed (timeout/dead element/communication). Apps that
    /// simply do not publish the attribute still use `minimized=false`; a transport failure must not.
    minimized_read_failed: bool,
    /// True when the discovery phase itself could not account for every CG layer-0 window. This is
    /// scan-level evidence duplicated onto every entry so the click path does not need a side channel.
    discovery_incomplete: bool,
    is_main: bool,
    /// Positive AXSubrole/AXFullScreen evidence; false or unavailable still permits the CG bounds fallback.
    is_fullscreen: Option<bool>,
    is_custom_root: bool,
    /// AXSubrole == AXFloatingWindow. The subrole follows the presentation state (Telegram's media
    /// viewer is AXDialog while large and AXFloatingWindow while windowed), so it cannot decide on
    /// its own: `floating_window_is_admissible` demands WindowServer evidence as well.
    is_floating_window: bool,
    /// The native tab bar this window exposes (only the selected tab's window has one), used by
    /// collect::fold_tab_group to identify the group's windows.
    tab_group: Option<TabGroupInfo>,
    /// Which app-level AX read produced this entry. It is not a boolean any more because there
    /// are three sources with different authority: kAXWindows is the app's own published list,
    /// the app's AXChildren carry real windows the app does not publish there (a Finder with an
    /// empty kAXWindows still hangs every window off AXChildren), and the key/main slots are a
    /// last resort that can also hand over helper overlays and child surfaces.
    origin: AxWindowOrigin,
}

/// Which app-level AX read produced a window entry. The distinction decides admission
/// (published entries skip the recovered path's checks, recovered ones do not) and it is what
/// `ax_published_pids` reports, so a source may never be silently upgraded to another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AxWindowOrigin {
    /// Named by the app's kAXWindows answer: the app's own list of its windows.
    Published,
    /// A direct AXChildren element whose AXRole is AXWindow, for an app whose kAXWindows did
    /// not name it. Measured on Finder (2026-10-25): kAXWindows answers [] while AXChildren
    /// lists every real window, so without this source all but the key/main window are lost.
    Children,
    /// Reached only through the kAXFocusedWindow/kAXMainWindow slots.
    KeyOrMain,
}

// The short TTL only coalesces rapid summon/lifecycle refreshes; expiry still requests a fresh
// authoritative AX snapshot.
const AX_SNAPSHOT_CACHE_TTL: Duration = Duration::from_millis(750);
static AX_SNAPSHOT_CACHE: LazyLock<Mutex<HashMap<i32, CachedAxSnapshot>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Per-element AX messaging timeout. `AXUIElementSetMessagingTimeout` applies per element and is
/// NOT inherited: with the timeout set only on the app element, the queries on the window elements
/// taken from AXWindows (AXTitle/AXRole/...) still use the system default of ~1.5s measured -- one
/// unresponsive app was enough to stall a whole collection pass by that much.
const AX_WINDOW_MESSAGING_TIMEOUT: f32 = 0.2;

/// The raise path runs its AX on the main thread, so its timeout is tighter than the collection
/// path: a timeout only loses the focus backstop (the SLPS fast raise already ran), whereas a
/// blocked main thread freezes the whole UI, including the next Cmd+Tab.
const AX_RAISE_MESSAGING_TIMEOUT: f32 = 0.25;

/// A window that was observed at a non-normal CG layer must keep that classification while the
/// same process instance and CGWindowID are alive. Some apps (notably Pixelmator-style helpers)
/// briefly report a floating form at layer 8 and later report the same window at layer 0.
///
/// PID alone is deliberately not part of the identity: macOS can recycle it. The process start
/// timestamp makes a new process incarnation unable to inherit the old window classification.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct WindowInstanceKey {
    pid: i32,
    process_start_time_us: u64,
    cgwid: u32,
}

static KNOWN_NON_NORMAL_WINDOWS: LazyLock<Mutex<HashSet<WindowInstanceKey>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

/// Windows AX has identified as one of an app's windows at least once (published by `kAXWindows`,
/// or recovered from the key/main slots).
///
/// The cross-desktop admission needs one piece of history: when an app's `kAXWindows` is
/// Space-filtered but its key/main slots still name a window, a CG window named by neither is a
/// secondary surface AX excludes -- 微信 keeps a 280x380 off-screen window titled 微信 beside its
/// real window, and admitting it produced a second, dead card. A window AX has *ever* identified is
/// not that case, so a real second window of the app (created on another desktop before this process
/// saw the app there) is still admitted once its desktop has been visited.
/// The AX-identity memory and its lifecycle, in one lock so a check, an insert and a cleanup are
/// atomic with respect to each other.
///
/// Validity is a lifecycle question, not a clock one: a destruction bumps `epoch`, every collection
/// records the epoch it began at, and an observation of a window or process incarnation destroyed
/// after that epoch is refused. A collection that began after the destruction -- including one that
/// sees a recycled CGWindowID or a new incarnation of a pid -- is unaffected. Marks are never
/// expired by time (they are a few bytes per destroyed window, bounded by one session), so a slow
/// collection can never outlive its veto.
#[derive(Default)]
pub(crate) struct AxIdentityMemory {
    known: HashSet<WindowInstanceKey>,
    /// CGWindowIDs destroyed, with the epoch at which each became invalid.
    destroyed_cgwids: HashMap<u32, u64>,
    /// Processes that ended: pid -> (incarnation that ended when known, epoch of the end). The veto
    /// is the epoch, not the incarnation: a termination callback can run before this pid's first AX
    /// query cached anything, and the cache holds the latest snapshot rather than the one that ended,
    /// so "the pid ended before this pass began" is the fact to act on.
    forgotten_processes: HashMap<i32, (Option<u64>, u64)>,
    epoch: u64,
    /// Identity passes currently open, counted per epoch: two passes can begin at the same epoch
    /// (no destruction between them), and each guard must unregister only its own. A destruction mark
    /// is only needed while a pass that began at or before it is still running, so closing the last
    /// such pass reclaims it.
    open_passes: std::collections::BTreeMap<u64, usize>,
}

static AX_IDENTITY: LazyLock<Mutex<AxIdentityMemory>> =
    LazyLock::new(|| Mutex::new(AxIdentityMemory::default()));

thread_local! {
    /// The epoch of the collection pass this thread is running (see `begin_ax_identity_pass`).
    static AX_IDENTITY_PASS_EPOCH: std::cell::Cell<Option<u64>> =
        const { std::cell::Cell::new(None) };
}

/// Reclaim destruction marks no open pass can still need: a mark only matters to a pass that began
/// at or before the destruction, so once every open pass is newer the marks can go.
fn prune_identity_marks(memory: &mut AxIdentityMemory) {
    match memory.open_passes.keys().next().copied() {
        Some(oldest_open) => {
            memory
                .destroyed_cgwids
                .retain(|_, epoch| *epoch > oldest_open);
            memory
                .forgotten_processes
                .retain(|_, (_, epoch)| *epoch > oldest_open);
        }
        None => {
            memory.destroyed_cgwids.clear();
            memory.forgotten_processes.clear();
        }
    }
}

/// Owns one identity pass: closing it (or dropping it) reclaims the marks that pass was the last
/// possible user of.
pub(crate) struct AxIdentityPassGuard(u64);

impl Drop for AxIdentityPassGuard {
    fn drop(&mut self) {
        AX_IDENTITY_PASS_EPOCH.with(|slot| slot.set(None));
        let mut memory = AX_IDENTITY.lock().unwrap();
        if let Some(count) = memory.open_passes.get_mut(&self.0) {
            *count -= 1;
            if *count == 0 {
                memory.open_passes.remove(&self.0);
            }
        }
        prune_identity_marks(&mut memory);
    }
}

/// Open an identity pass for this thread (collector entry points call this next to the scope pass).
pub(crate) fn begin_ax_identity_pass() -> AxIdentityPassGuard {
    let mut memory = AX_IDENTITY.lock().unwrap();
    let epoch = memory.epoch;
    *memory.open_passes.entry(epoch).or_insert(0) += 1;
    AX_IDENTITY_PASS_EPOCH.with(|slot| slot.set(Some(epoch)));
    AxIdentityPassGuard(epoch)
}

/// The identity pass the calling thread is in, or `None` when it never opened one.
fn ax_identity_pass_epoch() -> Option<u64> {
    AX_IDENTITY_PASS_EPOCH.with(|slot| slot.get())
}

/// Record that AX identified this window as one of the app's windows. Returns whether the record was
/// taken; a window or process incarnation invalidated since this pass began is refused inside the
/// same critical section that would insert it.
pub(crate) fn remember_ax_identity(
    pid: i32,
    process_start_time_us: Option<u64>,
    cgwid: u32,
) -> bool {
    if pid <= 0 || cgwid == 0 {
        return false;
    }
    let (Some(process_start_time_us), Some(pass_epoch)) =
        (process_start_time_us, ax_identity_pass_epoch())
    else {
        return false;
    };
    let key = WindowInstanceKey {
        pid,
        process_start_time_us,
        cgwid,
    };
    let mut memory = AX_IDENTITY.lock().unwrap();
    if memory
        .destroyed_cgwids
        .get(&cgwid)
        .is_some_and(|destroyed| *destroyed > pass_epoch)
    {
        return false;
    }
    if memory
        .forgotten_processes
        .get(&pid)
        .is_some_and(|(_, epoch)| *epoch > pass_epoch)
    {
        return false;
    }
    memory.known.retain(|entry| {
        entry.pid != key.pid || entry.process_start_time_us == key.process_start_time_us
    });
    memory.known.insert(key);
    true
}

pub(crate) fn is_ax_identified_window(
    pid: i32,
    process_start_time_us: Option<u64>,
    cgwid: u32,
) -> bool {
    if pid <= 0 || cgwid == 0 {
        return false;
    }
    let Some(process_start_time_us) = process_start_time_us else {
        return false;
    };
    let key = WindowInstanceKey {
        pid,
        process_start_time_us,
        cgwid,
    };
    AX_IDENTITY.lock().unwrap().known.contains(&key)
}

/// Whether AX has ever identified this window, ignoring the process incarnation (diagnostics only).
pub(crate) fn is_ax_identified_window_for_pid(pid: i32, cgwid: u32) -> bool {
    cgwid != 0
        && AX_IDENTITY
            .lock()
            .unwrap()
            .known
            .iter()
            .any(|entry| entry.pid == pid && entry.cgwid == cgwid)
}

pub(crate) fn forget_ax_identified_window(cgwid: u32) {
    if cgwid == 0 {
        return;
    }
    let mut memory = AX_IDENTITY.lock().unwrap();
    memory.epoch += 1;
    let epoch = memory.epoch;
    memory.destroyed_cgwids.insert(cgwid, epoch);
    memory.known.retain(|entry| entry.cgwid != cgwid);
    prune_identity_marks(&mut memory);
}

/// Forget every record of a process that ended. `process_start_time_us` is the incarnation that
/// ended: it must come from the identity cached while the process was alive, because re-resolving
/// the pid after termination can answer for a recycled pid instead.
pub(crate) fn forget_ax_identified_process(pid: i32, process_start_time_us: Option<u64>) {
    let mut memory = AX_IDENTITY.lock().unwrap();
    memory.epoch += 1;
    let epoch = memory.epoch;
    memory.known.retain(|entry| entry.pid != pid);
    memory
        .forgotten_processes
        .insert(pid, (process_start_time_us, epoch));
    // Reclaim inside the same critical section: with no older pass open the mark has no consumer.
    prune_identity_marks(&mut memory);
}

// The public-framework CG/CF/AX externs now live in ffi.rs (this module keeps only the
// private APIs loaded via skylight.rs).

#[cfg(test)]
mod ax_identity_tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    /// These tests share one process-wide memory (and its open-pass set), so they serialize.
    static TEST_LOCK: StdMutex<()> = StdMutex::new(());

    /// The identity protocol is what keeps a window AX refuses to name out of the cross-desktop
    /// candidate list; its orderings are asserted here because a single-window A2 cannot reach them.
    #[test]
    fn a_destroyed_window_is_refused_to_an_older_pass_and_allowed_to_a_newer_one() {
        let _guard = TEST_LOCK.lock().unwrap();
        let pid = 95_001;
        let start = Some(1_700_000_000_000_000u64);
        let cgwid = 95_101;

        let pass = begin_ax_identity_pass();
        assert!(remember_ax_identity(pid, start, cgwid));
        drop(pass);

        // The window dies while no pass is open.
        forget_ax_identified_window(cgwid);

        // A pass that began before the destruction (its epoch predates it) is refused...
        let stale_pass = begin_ax_identity_pass();
        // ...simulated by taking the epoch captured at open time and then destroying afterwards:
        let stale_epoch = AX_IDENTITY_PASS_EPOCH.with(|slot| slot.get());
        assert!(stale_epoch.is_some());
        forget_ax_identified_window(cgwid);
        assert!(
            !remember_ax_identity(pid, start, cgwid),
            "an observation from a pass that began before the destruction must be refused"
        );
        drop(stale_pass);

        // A pass that begins after it may record the recycled ID immediately.
        let fresh_pass = begin_ax_identity_pass();
        assert!(remember_ax_identity(pid, start, cgwid));
        drop(fresh_pass);
    }

    #[test]
    fn a_process_end_vetoes_observations_of_that_pid_even_without_a_cached_incarnation() {
        let _guard = TEST_LOCK.lock().unwrap();
        // The termination callback can run before this pid's first AX query cached anything, and the
        // cache holds the latest snapshot rather than the one that ended -- so the veto is the pid
        // plus the epoch, and the incarnation is only diagnostic.
        let pid = 95_002;
        let cgwid = 95_102;
        // A pass is already running when the process ends: its later observation must be refused.
        let stale = begin_ax_identity_pass();
        forget_ax_identified_process(pid, None);
        assert!(!remember_ax_identity(pid, Some(42), cgwid));
        drop(stale);

        // A pass that begins after the termination (a new incarnation) is unaffected.
        let fresh = begin_ax_identity_pass();
        assert!(remember_ax_identity(pid, Some(43), cgwid));
        drop(fresh);
    }

    #[test]
    fn destruction_marks_are_reclaimed_once_no_older_pass_is_open() {
        let _guard = TEST_LOCK.lock().unwrap();
        let pid = 95_003;
        let cgwid = 95_103;

        // A pass is running when the window and the process are invalidated: both marks must stay,
        // because that pass may still publish an observation taken before the invalidation.
        let older = begin_ax_identity_pass();
        forget_ax_identified_window(cgwid);
        forget_ax_identified_process(pid, None);
        {
            let marks = AX_IDENTITY.lock().unwrap();
            assert!(marks.destroyed_cgwids.contains_key(&cgwid));
            assert!(marks.forgotten_processes.contains_key(&pid));
        }

        // Closing the last pass that old reclaims them in the same step.
        drop(older);
        {
            let marks = AX_IDENTITY.lock().unwrap();
            assert!(marks.destroyed_cgwids.is_empty());
            assert!(marks.forgotten_processes.is_empty());
        }

        // With no pass open at all, a new invalidation is reclaimed immediately.
        forget_ax_identified_window(cgwid);
        forget_ax_identified_process(pid, None);
        let marks = AX_IDENTITY.lock().unwrap();
        assert!(marks.destroyed_cgwids.is_empty());
        assert!(marks.forgotten_processes.is_empty());
    }

    #[test]
    fn two_passes_at_the_same_epoch_each_hold_their_own_mark() {
        // No destruction between the two opens means both passes share an epoch: closing one must
        // not reclaim a mark the other still needs (a `BTreeSet` keyed by epoch would have collapsed
        // them into one entry). The veto itself is asserted by
        // `a_destroyed_window_is_refused_to_an_older_pass_and_allowed_to_a_newer_one`, which keeps
        // the pass epoch installed while it checks the refusal.
        let _guard = TEST_LOCK.lock().unwrap();
        let pid = 95_004;
        let cgwid = 95_104;
        let first = begin_ax_identity_pass();
        let second = begin_ax_identity_pass();
        forget_ax_identified_window(cgwid);
        forget_ax_identified_process(pid, None);

        drop(first);
        {
            let marks = AX_IDENTITY.lock().unwrap();
            assert!(
                marks.destroyed_cgwids.contains_key(&cgwid)
                    && marks.forgotten_processes.contains_key(&pid),
                "the second pass still needs both marks"
            );
        }
        drop(second);
        let marks = AX_IDENTITY.lock().unwrap();
        assert!(marks.destroyed_cgwids.is_empty());
        assert!(marks.forgotten_processes.is_empty());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::smoke_verdict::smoke_runner;

    /// A full-list query that must not run: the on-screen path and the failed-query path both decide
    /// without it, and copying the whole window list there would be pure cost.
    fn never_copies_the_full_list() -> Option<(bool, Option<bool>)> {
        panic!("the full window list must not be read for this answer");
    }

    /// The reported defect: a minimized window is off screen but alive. The targeted query omits it,
    /// and answering "gone" from that omission made every click on such a card die at its presence
    /// check.
    #[test]
    fn an_offscreen_window_is_present_and_not_gone() {
        let answer = resolve_presence(Some((false, None)), || Some((true, Some(false))));
        assert_eq!(answer, Some((true, Some(false))));
    }

    /// The only proven-destroyed arm: the query that reaches off-screen windows was read and did not
    /// carry this one.
    #[test]
    fn a_window_the_full_list_also_omits_is_gone() {
        let answer = resolve_presence(Some((false, None)), || Some((false, None)));
        assert_eq!(answer, Some((false, None)));
    }

    /// A targeted query that could not run says nothing. Treating it as destruction is how a raise
    /// reports a window it merely failed to see.
    #[test]
    fn a_failed_targeted_query_is_unknown_and_does_not_consult_the_list() {
        let answer: Option<(bool, Option<bool>)> =
            resolve_presence(None, never_copies_the_full_list);
        assert_eq!(answer, None);
    }

    /// An off-screen answer is unreadable as a presence verdict: it stays unknown, never "gone".
    #[test]
    fn a_failed_full_list_query_is_unknown() {
        let answer = resolve_presence(Some((false, None)), || None);
        assert_eq!(answer, None);
    }

    /// The decode the regression turned on: a listed entry that omits the on-screen key is a window
    /// that is not on screen. Asserting the merge with a hand-made `Some(false)` would keep passing
    /// if the decode went back to "unknown".
    #[test]
    fn a_listed_window_without_an_onscreen_key_is_off_screen() {
        assert_eq!(listed_on_screen(None), Some(false));
        assert_eq!(listed_on_screen(Some(false)), Some(false));
        assert_eq!(listed_on_screen(Some(true)), Some(true));
    }

    /// The on-screen path is the common one and keeps the targeted entry's own on-screen flag.
    #[test]
    fn an_onscreen_window_keeps_its_targeted_answer() {
        let answer = resolve_presence(Some((true, Some(true))), never_copies_the_full_list);
        assert_eq!(answer, Some((true, Some(true))));
    }

    /// The exclusion matcher: exact bundle id, surrounding whitespace ignored, case folded. It is
    /// the one rule the loader, the settings list and the collector share, so a change here changes
    /// all three.
    #[test]
    fn the_exclusion_matcher_folds_case_and_whitespace() {
        let list = vec![
            "  com.apple.Safari  ".to_string(),
            "com.example.Editor".to_string(),
        ];
        assert!(excluded_app_matches(&list, Some("com.apple.Safari")));
        assert!(excluded_app_matches(&list, Some(" COM.APPLE.SAFARI ")));
        assert!(excluded_app_matches(&list, Some("com.example.editor")));
        assert!(!excluded_app_matches(&list, Some("com.apple.Safari2")));
        assert!(!excluded_app_matches(&list, Some("com.other.App")));
        // A prefix is not a match: the whole identifier is compared.
        assert!(!excluded_app_matches(&list, Some("com.apple.Saf")));
    }

    /// Fail-open: an unresolved or empty identifier, and an empty list, exclude nothing. The
    /// clipboard's list is fail-closed because a leaked copy is irreversible; this one is a display
    /// filter, so hiding an app it cannot identify would be the worse failure.
    #[test]
    fn the_exclusion_matcher_never_matches_an_unresolved_application() {
        let list = vec!["com.apple.Safari".to_string()];
        assert!(!excluded_app_matches(&list, None));
        assert!(!excluded_app_matches(&list, Some("")));
        assert!(!excluded_app_matches(&list, Some("   ")));
        assert!(!excluded_app_matches(&[], Some("com.apple.Safari")));
        // An entry that is nothing but whitespace cannot match anything either.
        let blank = vec!["   ".to_string()];
        assert!(!excluded_app_matches(&blank, Some("")));
    }

    /// The subscription rule, and the counter-example that keeps it from being confused with the
    /// display list: a fully transparent layer-0 window is subscribed (it can become visible
    /// without a re-enumeration) but is filtered out of the switcher.
    #[test]
    fn the_subscription_rule_admits_layer_zero_and_ignores_alpha() {
        // Ordinary layer-0 window of a live process: subscribed.
        assert!(admits_subscription(0, 501, 42));
        // Absent keys default to layer 999 / pid -1 / window 0: rejected.
        assert!(!admits_subscription(999, 501, 42));
        assert!(!admits_subscription(0, -1, 42));
        assert!(!admits_subscription(0, 501, 0));
        // Non-zero layers are rejected even with a valid pid and id; this is the rule the
        // earlier wrong counter-example violated.
        assert!(!admits_subscription(101, 501, 42));
        // The rule takes no alpha argument at all: the CG-display filter that drops alpha<=0 is
        // the *other* set's rule, which is what makes them differ.
    }

    /// The predicate `window_server_candidates` is now defined on: it admits exactly the
    /// layer-0 rows with a live pid and a non-zero window id, and nothing else.
    #[test]
    fn the_extracted_rule_admits_exactly_the_layer_zero_rows() {
        let rows = [
            (0, 501, 42u32, true),
            (0, 501, 43u32, true),
            (999, 501, 44u32, false),
            (101, 502, 45u32, false),
            (0, -1, 46u32, false),
            (0, 503, 0u32, false),
        ];
        for (layer, pid, window_id, expected) in rows {
            assert_eq!(
                admits_subscription(layer, pid, window_id),
                expected,
                "layer={layer} pid={pid} window={window_id}"
            );
        }
    }

    /// The whole production rule -- predicate, dedup key, first-occurrence-wins -- driven through
    /// the same `fold_subscriptions` the CF walk calls. Deleting the dedup or changing its key
    /// fails this, because the fold is the code under test, not a copy of it.
    #[test]
    fn the_production_fold_deduplicates_by_window_and_pid() {
        // A repeated pair, a second window of the same pid, a same-window pair under a
        // different pid, and rows the predicate must reject.
        let rows = [
            (0, 501, 42u32),
            (0, 501, 42u32),
            (0, 501, 43u32),
            (0, 502, 42u32),
            (999, 501, 44u32),
            (0, -1, 45u32),
            (0, 501, 0u32),
        ];
        assert_eq!(
            fold_subscriptions(rows),
            vec![(42, 501), (43, 501), (42, 502)],
            "each surviving pair once, first occurrence wins, rejected rows absent"
        );
    }

    /// A fully transparent layer-0 window is subscribed (it can become visible without a
    /// re-enumeration) even though the display list filters it out. The rule takes no alpha
    /// argument at all, which is exactly what makes the two sets differ.
    #[test]
    fn the_fold_has_no_alpha_notion() {
        // The same row the display filter drops (alpha <= 0) still produces a subscription.
        assert_eq!(fold_subscriptions([(0, 501, 42u32)]), vec![(42, 501)]);
    }

    /// The "previous app" candidate: never this app, never the app already in front (the most
    /// recent activation is almost always that one), and only a regular application. A→B then the
    /// binding from B must reach A; triggering it again from A must reach B.
    #[test]
    fn previous_app_skips_itself_and_the_frontmost_app() {
        let regular = |_pid: i32| true;
        // Recently activated: B (frontmost), then this app, then A.
        let candidates = [200, 100, 300];
        assert_eq!(
            previous_app_candidate(&candidates, 100, 200, regular),
            Some(300)
        );
        // The round trip: now A is frontmost and B is next.
        let candidates = [300, 200, 100];
        assert_eq!(
            previous_app_candidate(&candidates, 100, 300, regular),
            Some(200)
        );
        // Nothing else: no candidate at all, rather than activating the front app again.
        assert_eq!(previous_app_candidate(&[200, 100], 100, 200, regular), None);
        // Accessory/background processes are skipped in favour of the next regular one.
        let only_regular = |pid: i32| pid != 400;
        assert_eq!(
            previous_app_candidate(&[400, 200, 100, 300], 100, 200, only_regular),
            Some(300)
        );
    }

    /// Smoke (GUI/ObjC runtime): verifies that objc2's exception boundary really contains an
    /// Objective-C exception. This is the crash backstop of the AX collection path: without it the
    /// exception terminates the process via `__rust_foreign_exception` (see the 2026-09-17 22:20
    /// crash report). Requires a GUI session, hence #[ignore]; run with
    /// `cargo test -- --ignored objc_exception_guard_contains_a_raise`.
    // SMOKE_CELL=M1 -- read by scripts/smoke-runners.sh, which refuses a runner
    // without exactly one declaration. Raises an Objective-C exception inside a guard and asserts it is contained; in-process only.
    #[test]
    #[ignore]
    fn objc_exception_guard_contains_a_raise() {
        smoke_runner!("objc_exception_guard_contains_a_raise", 1, {
            use objc2::runtime::AnyObject;
            use objc2::{class, msg_send};
            unsafe {
                let name = crate::ffi::make_nsstring("OhMyTabSmokeException");
                let reason = crate::ffi::make_nsstring("raised by the smoke test");
                let exception: *mut AnyObject = msg_send![
                    class!(NSException),
                    exceptionWithName: name,
                    reason: reason,
                    userInfo: std::ptr::null_mut::<AnyObject>()
                ];
                crate::ffi::CFRelease(name as *const c_void);
                crate::ffi::CFRelease(reason as *const c_void);
                assert!(!exception.is_null(), "NSException must be constructible");

                let caught = objc2::exception::catch(std::panic::AssertUnwindSafe(|| {
                    let _: () = msg_send![exception, raise];
                    "unreachable"
                }));
                let err =
                    caught.expect_err("the raised exception must be caught, not abort the process");
                // The Debug output carries the NSException's name for log-based diagnosis (the
                // collection path logs the same way).
                let text = format!("{err:?}");
                assert!(
                    text.contains("OhMyTabSmokeException"),
                    "exception name must surface in the log text: {text}"
                );
            }
        });
    }

    #[test]
    fn icon_miss_log_is_rate_limited_per_identity() {
        // One pass per (pid, key); distinct identities are independent; no identity -> never
        // limited.
        assert!(icon_miss_unlogged(910001, Some("test.icon.miss.a")));
        assert!(!icon_miss_unlogged(910001, Some("test.icon.miss.a")));
        assert!(icon_miss_unlogged(910002, Some("test.icon.miss.a")));
        assert!(icon_miss_unlogged(910001, Some("test.icon.miss.b")));
        assert!(icon_miss_unlogged(910003, None));
        assert!(icon_miss_unlogged(910003, None));
    }

    #[test]
    fn raise_generation_supersedes_older_jobs() {
        // Each committed switch bumps a new generation; older ones immediately go stale and
        // background jobs abort on that check, so a stale job can never re-raise an old window.
        let first = RAISE_GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        assert!(raise_intent_current(first));
        let second = RAISE_GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        assert!(!raise_intent_current(first));
        assert!(raise_intent_current(second));
    }

    #[test]
    fn ax_only_backfill_asks_the_window_only_when_the_snapshot_lacks_it() {
        // A snapshot entry is authoritative and free, so the query must not run.
        let mut queried = false;
        assert_eq!(
            ax_only_layer_for_backfill(Some(101), || {
                queried = true;
                Some(0)
            }),
            Some(101)
        );
        assert!(
            !queried,
            "a layer the pass snapshot already has must not cost a WindowServer query"
        );

        // The pass snapshot is read before the AX phase, so its absence is not evidence of
        // anything: the fresh query decides. A floating window (a media viewer at layer 101) that
        // the snapshot missed stays out of the switcher.
        assert_eq!(ax_only_layer_for_backfill(None, || Some(101)), Some(101));
        assert!(!should_backfill_ax_window(ax_only_layer_for_backfill(
            None,
            || Some(101)
        )));

        // Nothing reported for this window: the AX backfill keeps recovering orderOut'd windows.
        assert_eq!(ax_only_layer_for_backfill(None, || None), None);
        assert!(should_backfill_ax_window(ax_only_layer_for_backfill(
            None,
            || None
        )));
    }

    #[test]
    fn ax_subrole_keep_rule_accepts_standard_and_titled_dialog() {
        use super::ax_subrole_kept;
        // Standard windows: any title.
        assert!(ax_subrole_kept(
            Some("AXStandardWindow"),
            Some("AXWindow"),
            false
        ));
        assert!(ax_subrole_kept(
            Some("AXFullScreen"),
            Some("AXWindow"),
            false
        ));
        assert!(ax_subrole_kept(
            Some("AXStandardWindow"),
            Some("AXWindow"),
            true
        ));
        // AXDialog (JetBrains main windows): must be titled.
        assert!(ax_subrole_kept(Some("AXDialog"), Some("AXWindow"), true));
        assert!(!ax_subrole_kept(Some("AXDialog"), Some("AXWindow"), false));
        // Xcode reports ordinary windows as AXUnknown, but only with AXWindow role and title.
        assert!(ax_subrole_kept(Some("AXUnknown"), Some("AXWindow"), true));
        assert!(!ax_subrole_kept(Some("AXUnknown"), Some("AXWindow"), false));
        assert!(!ax_subrole_kept(Some("AXUnknown"), Some("AXButton"), true));
        // AXFloatingWindow: Telegram reports its windowed media viewer this way, and the subrole
        // flips with the presentation state, so the walk lets a titled one through and the pairing
        // stage demands WindowServer evidence instead.
        assert!(ax_subrole_kept(
            Some("AXFloatingWindow"),
            Some("AXWindow"),
            true
        ));
        assert!(!ax_subrole_kept(
            Some("AXFloatingWindow"),
            Some("AXWindow"),
            false
        ));
        assert!(!ax_subrole_kept(
            Some("AXFloatingWindow"),
            Some("AXButton"),
            true
        ));
        // Popups/panels/invisible windows: always filtered.
        assert!(!ax_subrole_kept(Some("AXSheet"), Some("AXWindow"), true));
        assert!(!ax_subrole_kept(Some("AXDrawer"), Some("AXWindow"), true));
        // Missing subrole (some apps don't set it) -> standard.
        assert!(ax_subrole_kept(None, None, false));
    }

    #[test]
    fn a_titled_floating_window_needs_the_ordinary_window_shape() {
        use super::floating_window_is_admissible;
        // Telegram's windowed media viewer: layer 0, 880x660 -- Mission Control lists it, so must we.
        assert!(floating_window_is_admissible(
            0,
            (369.0, 190.0, 880.0, 660.0)
        ));
        // A floating window above layer 0 (menu, HUD, palette) stays out.
        assert!(!floating_window_is_admissible(
            4,
            (369.0, 190.0, 880.0, 660.0)
        ));
        assert!(!floating_window_is_admissible(
            101,
            (0.0, 0.0, 1470.0, 956.0)
        ));
        // Too small to be a switch destination at layer 0 (a floating utility strip).
        assert!(!floating_window_is_admissible(0, (0.0, 0.0, 64.0, 33.0)));
        assert!(floating_window_is_admissible(0, (0.0, 0.0, 100.0, 50.0)));
        // The whole admission rule, as both pairing paths call it: the viewer again, then the same
        // shape as a floating palette (above layer 0) and as a tiny strip -- both rejected.
        use super::window_admission;
        assert!(window_admission(
            0,
            false,
            Some(false),
            true,
            (369.0, 190.0, 880.0, 660.0)
        ));
        assert!(!window_admission(
            4,
            false,
            Some(false),
            true,
            (369.0, 190.0, 880.0, 660.0)
        ));
        assert!(!window_admission(
            0,
            false,
            Some(false),
            true,
            (0.0, 0.0, 64.0, 33.0)
        ));
        // A non-floating window keeps the old layer rule: a non-zero layer needs main or fullscreen.
        assert!(window_admission(
            101,
            true,
            Some(false),
            false,
            (0.0, 0.0, 10.0, 10.0)
        ));
        assert!(!window_admission(
            101,
            false,
            Some(false),
            false,
            (0.0, 0.0, 10.0, 10.0)
        ));
    }

    #[test]
    fn the_floating_size_rule_survives_the_ax_only_backfill() {
        use super::{backfill_admission, window_admission};
        // A titled AXFloatingWindow whose WindowServer shape is a small floating strip: the pairing
        // stage rejects it...
        assert!(!window_admission(
            0,
            false,
            Some(false),
            true,
            (0.0, 0.0, 64.0, 33.0)
        ));
        // ...and the AX-only backfill, which publishes a window from AX alone with zero bounds and
        // used to check the layer only, must not restore it: same pass, same shape, same rejection.
        // (It is a regression guard: the backfill's `should_backfill_ax_window(Some(0))` is true,
        // which is what let a rejected floating window come back as a zero-bounds card.)
        assert!(!backfill_admission(
            Some(0),
            Some((0.0, 0.0, 64.0, 33.0)),
            false,
            false,
            false,
            true
        ));
        // A substantial floating window is restored, because this pass's snapshot described it.
        assert!(backfill_admission(
            Some(0),
            Some((369.0, 190.0, 880.0, 660.0)),
            false,
            false,
            false,
            true
        ));
        // No CG entry at all -> no shape evidence -> a floating window stays out.
        assert!(!backfill_admission(None, None, false, false, false, true));
        // Non-floating windows keep the backfill they had: a missing CG entry is still an
        // orderOut'd window AX may legitimately restore.
        assert!(backfill_admission(None, None, false, false, false, false));
        // The other backfill rules still hold: sticky drops, a non-main custom root drops, an
        // attached-surface-free substantial ordinary window at layer 0 comes back.
        assert!(!backfill_admission(
            Some(0),
            Some((0.0, 0.0, 880.0, 660.0)),
            true,
            false,
            false,
            false
        ));
        assert!(!backfill_admission(
            Some(0),
            Some((0.0, 0.0, 880.0, 660.0)),
            false,
            true,
            false,
            false
        ));
        assert!(backfill_admission(
            Some(0),
            Some((0.0, 0.0, 880.0, 660.0)),
            false,
            false,
            false,
            false
        ));
    }

    #[test]
    fn ax_fullscreen_detection_preserves_unknown_state_for_bounds_fallback() {
        use super::ax_fullscreen_from_attributes;
        assert_eq!(
            ax_fullscreen_from_attributes(Some("AXFullScreen"), None),
            Some(true)
        );
        assert_eq!(
            ax_fullscreen_from_attributes(Some("AXStandardWindow"), None),
            Some(false)
        );
        assert_eq!(ax_fullscreen_from_attributes(None, None), None);
        assert_eq!(
            ax_fullscreen_from_attributes(Some("AXStandardWindow"), Some(true)),
            Some(true)
        );
        assert_eq!(
            ax_fullscreen_from_attributes(Some("AXFullScreen"), Some(false)),
            Some(true)
        );
        assert_eq!(
            ax_fullscreen_from_attributes(Some("AXStandardWindow"), Some(false)),
            Some(false)
        );
    }

    #[test]
    fn ax_backfill_keeps_ordered_out_windows_but_rejects_overlay_layers() {
        use super::should_backfill_ax_window;

        // A CG entry missing means orderOut/off-screen; AX may legitimately restore it.
        assert!(should_backfill_ax_window(None));
        // Layer 0 is a normal window, even if it was skipped for another display filter.
        assert!(should_backfill_ax_window(Some(0)));
        // Non-zero layers are app-owned overlays/menus, not switcher targets.
        assert!(!should_backfill_ax_window(Some(101)));
    }

    #[test]
    fn non_normal_windows_need_main_or_fullscreen_semantics() {
        assert!(admissible_window_placement(0, false, false));
        assert!(admissible_window_placement(3, true, false));
        assert!(admissible_window_placement(101, false, true));
        assert!(!admissible_window_placement(3, false, false));
    }

    #[test]
    fn custom_roots_use_the_substantial_size_boundary() {
        assert!(custom_window_is_substantial((0.0, 0.0, 100.0, 50.0)));
        assert!(!custom_window_is_substantial((0.0, 0.0, 99.0, 50.0)));
        assert!(!custom_window_is_substantial((0.0, 0.0, 100.0, 49.0)));
    }

    #[test]
    fn attached_surfaces_are_not_independent_destinations() {
        assert!(!is_attached_surface(None));
        assert!(!is_attached_surface(Some(0)));
        assert!(is_attached_surface(Some(94)));
    }

    fn window(pid: i32, wid: u32) -> WindowInfo {
        WindowInfo {
            pid,
            window_id: wid,
            app_name: String::new(),
            window_title: String::new(),
            icon_path: None,
            is_active: false,
            minimized: false,
            app_hidden: false,
            fullscreen: false,
            on_other_desktop: false,
            bounds: (0.0, 0.0, 0.0, 0.0),
            state: Default::default(),
        }
    }

    #[test]
    fn candidate_window_elements_keep_published_order_and_append_key_and_main() {
        // The sources fold into one candidate list: kAXWindows order first, then children, then
        // the focused and main slots; a window repeated in a later source keeps its first
        // occurrence, so its origin is the most authoritative source that named it.
        let published = [(10u32, 'a'), (11, 'b')];
        assert_eq!(
            candidate_window_elements(&published, &[], Some((11, 'B')), Some((12, 'c'))),
            vec![
                (10, 'a', AxWindowOrigin::Published),
                (11, 'b', AxWindowOrigin::Published),
                (12, 'c', AxWindowOrigin::KeyOrMain),
            ]
        );
    }

    #[test]
    fn candidate_window_elements_recover_children_when_published_is_empty() {
        // The measured Finder shape (2026-10-25): kAXWindows answers [], main and focused both
        // name the same window, and AXChildren lists every real window. Before the children
        // source existed this produced exactly one card.
        let children = [(134030u32, 'o'), (133495, 'e'), (133456, 'p')];
        assert_eq!(
            candidate_window_elements(&[], &children, Some((134030, 'O')), Some((134030, 'M'))),
            vec![
                (134030, 'o', AxWindowOrigin::Children),
                (133495, 'e', AxWindowOrigin::Children),
                (133456, 'p', AxWindowOrigin::Children),
            ]
        );
    }

    #[test]
    fn candidate_window_elements_published_wins_over_children_and_slots() {
        // A window the app did publish keeps Published even when children and the slots also
        // name it: admission differs by origin, so the source may not be downgraded by a merge.
        let published = [(10u32, 'a')];
        let children = [(10, 'A'), (11, 'b')];
        assert_eq!(
            candidate_window_elements(&published, &children, Some((11, 'B')), Some((10, 'x'))),
            vec![
                (10, 'a', AxWindowOrigin::Published),
                (11, 'b', AxWindowOrigin::Children),
            ]
        );
    }

    #[test]
    fn candidate_window_elements_survive_an_empty_published_list() {
        // An empty array is not "no windows": kAXWindows answers empty when every window lives
        // on another Space while focused/main still hand the window over, so returning early on
        // empty would drop exactly the evidence that discovers it. Recovered entries carry an
        // origin so callers can apply the normal discovery and Space-membership filters.
        assert_eq!(
            candidate_window_elements(&[], &[], Some((7, 'k')), None),
            vec![(7, 'k', AxWindowOrigin::KeyOrMain)]
        );
        // focused and main usually point at the same window, which must not become two cards.
        assert_eq!(
            candidate_window_elements(&[], &[], Some((7, 'k')), Some((7, 'm'))),
            vec![(7, 'k', AxWindowOrigin::KeyOrMain)]
        );
    }

    #[test]
    fn candidate_window_elements_dedupe_by_window_id_then_by_element() {
        // The same window is a different object per slot: dedupe by window id so per-element attribute
        // queries are not repeated.
        let published = [(10u32, 'a'), (10, 'A'), (11, 'b')];
        assert_eq!(
            candidate_window_elements(&published, &[], Some((10, 'x')), Some((11, 'y'))),
            vec![
                (10, 'a', AxWindowOrigin::Published),
                (11, 'b', AxWindowOrigin::Published),
            ]
        );
        // Elements with no window id are deduped by the element itself.
        assert_eq!(
            candidate_window_elements(&[(0u32, 'z')], &[], Some((0, 'z')), None),
            vec![(0, 'z', AxWindowOrigin::Published)]
        );
        // The window is only empty when every source is empty.
        assert!(candidate_window_elements::<char>(&[], &[], None, None).is_empty());
    }

    #[test]
    fn untitled_exemption_needs_windows_and_every_title_empty() {
        fn info(title: &str) -> AxWindowInfo {
            AxWindowInfo {
                cgwid: 1,
                title: title.to_string(),
                minimized: false,
                minimized_read_failed: false,
                discovery_incomplete: false,
                is_main: false,
                is_fullscreen: Some(false),
                is_custom_root: false,
                is_floating_window: false,
                origin: AxWindowOrigin::Published,
                tab_group: None,
            }
        }
        // All untitled -> exempt (apps that draw their own title bar).
        assert!(windows_are_all_untitled(&[info(""), info("")]));
        assert!(!windows_are_all_untitled(&[info(""), info("title")]));
        // Seeing no windows is not the same as untitled windows: an empty set gets no exemption.
        assert!(!windows_are_all_untitled(&[]));
    }

    #[test]
    fn choose_switchable_capture_window_prefers_focus_and_rejects_thin_windows() {
        let mut focused = window(10, 101);
        focused.bounds = (0.0, 0.0, 900.0, 600.0);
        let mut larger = window(10, 102);
        larger.bounds = (0.0, 0.0, 1200.0, 800.0);
        let mut tiny = window(10, 103);
        tiny.bounds = (0.0, 0.0, 80.0, 80.0);
        let mut minimized = window(10, 104);
        minimized.bounds = (0.0, 0.0, 1200.0, 800.0);
        minimized.minimized = true;
        let windows = vec![focused.clone(), larger, tiny.clone(), minimized];

        assert_eq!(
            choose_switchable_capture_window(&windows, Some(101), 999)
                .map(|window| window.window_id),
            Some(101)
        );
        assert_eq!(
            choose_switchable_capture_window(&windows, Some(999), 999)
                .map(|window| window.window_id),
            Some(102)
        );
        assert_eq!(choose_switchable_capture_window(&[tiny], None, 0), None);
        assert_eq!(
            choose_switchable_capture_window(&[focused], None, 101).map(|window| window.window_id),
            Some(101)
        );

        // A window on another desktop cannot be captured, so the prewarm target must skip it even
        // when it is the app's frontmost window -- otherwise the switch would spend capture work on
        // a frame the WindowServer cannot produce.
        let mut cross_desktop = window(10, 105);
        cross_desktop.bounds = (0.0, 0.0, 1200.0, 800.0);
        cross_desktop.on_other_desktop = true;
        assert_eq!(
            choose_switchable_capture_window(&[cross_desktop.clone()], Some(105), 105),
            None
        );
        let mut local = window(10, 106);
        local.bounds = (0.0, 0.0, 1200.0, 800.0);
        assert_eq!(
            choose_switchable_capture_window(&[cross_desktop, local], Some(105), 105)
                .map(|window| window.window_id),
            Some(106)
        );
    }

    #[test]
    fn fnv1a_hex_is_deterministic_and_stable() {
        // Same input -> same output; 16 hex chars, no '/' (filename-safe).
        let a = fnv1a64_hex("/Applications/Safari.app/Contents/MacOS/Safari");
        let b = fnv1a64_hex("/Applications/Safari.app/Contents/MacOS/Safari");
        assert_eq!(a, b);
        assert_eq!(a.len(), 16);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        // Different paths should yield different keys (vanishingly low collision chance).
        assert_ne!(
            fnv1a64_hex("/Applications/Safari.app"),
            fnv1a64_hex("/Applications/Firefox.app")
        );
        assert_ne!(fnv1a64_hex(""), fnv1a64_hex("x"));
    }

    #[test]
    fn sort_windows_by_mru_orders_most_recent_first() {
        let now = Instant::now();
        let mut mru = MruMap::new();
        // Window (1,100) was active 5s ago and (2,200) 1s ago -> the latter comes first.
        mru.insert((1, 100), now - std::time::Duration::from_secs(5));
        mru.insert((2, 200), now - std::time::Duration::from_secs(1));
        let mut ws = vec![window(1, 100), window(2, 200)];
        sort_windows_by_mru(&mut ws, &mru, now);
        assert_eq!((ws[0].pid, ws[0].window_id), (2, 200));
        assert_eq!((ws[1].pid, ws[1].window_id), (1, 100));
    }

    #[test]
    fn sort_windows_by_mru_no_record_sorted_last() {
        // Windows without an MRU record fall back to 999s — after all recorded ones.
        let now = Instant::now();
        let mut mru = MruMap::new();
        mru.insert((1, 100), now - std::time::Duration::from_secs(60));
        let mut ws = vec![window(9, 999), window(1, 100)];
        sort_windows_by_mru(&mut ws, &mru, now);
        assert_eq!((ws[0].pid, ws[0].window_id), (1, 100));
        assert_eq!((ws[1].pid, ws[1].window_id), (9, 999));
    }

    #[test]
    fn newly_discovered_windows_preserve_activation_timeline() {
        // Edge starts on a new tab, then restores and focuses ChatGPT: the restored window's
        // explicit focus bump is newest, the new tab keeps Edge's activation seed, and apps
        // used earlier follow in order.
        let now = Instant::now();
        let ancient = now - Duration::from_secs(86_400);
        let edge_activated = now - Duration::from_secs(2);
        let mut mru = MruMap::new();
        mru.insert((20, 200), now - Duration::from_secs(10)); // RustRover
        mru.insert((30, 300), now - Duration::from_secs(20)); // Ghostty
        initialize_window_mru(&mut mru, 10, 101, Some(edge_activated), ancient, 0); // new tab
        initialize_window_mru(&mut mru, 10, 102, Some(edge_activated), ancient, 1); // ChatGPT
        mru.insert((10, 102), now); // restored focused window

        let mut ws = vec![
            window(30, 300),
            window(10, 101),
            window(20, 200),
            window(10, 102),
        ];
        sort_windows_by_mru(&mut ws, &mru, now);
        let order: Vec<(i32, u32)> = ws.iter().map(|w| (w.pid, w.window_id)).collect();
        assert_eq!(order, vec![(10, 102), (10, 101), (20, 200), (30, 300)]);
    }

    #[test]
    fn app_activation_does_not_bump_existing_sibling_window() {
        // `or_insert` does not overwrite an existing window: activating browser window A
        // leaves old sibling B at its own older MRU.
        let now = Instant::now();
        let old_sibling_mru = now - Duration::from_secs(60);
        let mut mru = MruMap::from([((10, 100), old_sibling_mru)]);
        initialize_window_mru(
            &mut mru,
            10,
            100,
            Some(now - Duration::from_secs(1)),
            now - Duration::from_secs(86_400),
            0,
        );
        assert_eq!(mru.get(&(10, 100)), Some(&old_sibling_mru));
    }

    #[test]
    fn new_window_without_activation_uses_ancient_fallback() {
        let now = Instant::now();
        let ancient = now - Duration::from_secs(86_400);
        let mut mru = MruMap::new();
        initialize_window_mru(&mut mru, 10, 100, None, ancient, 3);
        assert_eq!(
            mru.get(&(10, 100)),
            Some(&(ancient - Duration::from_millis(3)))
        );
    }

    #[test]
    fn frontmost_fallback_never_selects_another_app() {
        let mut own_front = window(10, 100);
        own_front.minimized = true;
        let ws = vec![window(20, 200), own_front];
        assert_eq!(frontmost_fallback(&ws, Some(10)), None);
        assert_eq!(frontmost_fallback(&ws, Some(20)), Some((20, 200)));
        assert_eq!(frontmost_fallback(&ws, None), None);
    }

    #[test]
    fn seed_groups_windows_by_app_in_system_front_to_back_order() {
        // Startup seed: same-app windows group together, apps follow the front-to-back
        // first-appearance order, per-app windows keep the CG z-order, and everything
        // sorts ahead of the 999s no-record fallback -- the core of "order matches the
        // native app order after restart".
        let now = Instant::now();
        // A jumbled CG window stream exposes the grouping: after app_order/app_windows,
        // the display order must be App1(100,200) / App2(300) / App3(400,500), with each
        // app's windows in CG appearance order.
        let app_order = vec![1, 2, 3];
        let app_windows: HashMap<i32, Vec<u32>> = [
            (1, vec![200, 100]), // CG order: 200 comes first (further forward)
            (2, vec![300]),
            (3, vec![400, 500]),
        ]
        .into_iter()
        .collect();
        let mru = seed_timestamps(&app_order, &app_windows, now);

        let mut ws = vec![
            window(3, 500),
            window(1, 100),
            window(2, 300),
            window(3, 400),
            window(1, 200),
            window(9, 999), // no-record fallback
        ];
        sort_windows_by_mru(&mut ws, &mru, now);
        let order: Vec<(i32, u32)> = ws.iter().map(|w| (w.pid, w.window_id)).collect();
        assert_eq!(
            order,
            vec![(1, 200), (1, 100), (2, 300), (3, 400), (3, 500), (9, 999)],
            "seeded order must group apps and keep the per-app CG order"
        );
    }

    #[test]
    fn prune_mru_drops_only_dead_entries() {
        let now = Instant::now();
        let mut mru = MruMap::new();
        mru.insert((1, 100), now);
        mru.insert((2, 200), now); // dead entry
        mru.insert((3, 300), now); // dead entry
        let live: HashSet<(i32, u32)> = [(1, 100), (4, 400)].into_iter().collect();
        let confirmed: HashSet<i32> = [1, 2, 3].into_iter().collect();
        let pruned = prune_mru(&mut mru, &live, &confirmed);
        assert_eq!(pruned, 2);
        assert!(mru.contains_key(&(1, 100)));
        assert_eq!(mru.len(), 1);
        // Nothing to drop -> 0 and the map is untouched.
        assert_eq!(prune_mru(&mut mru, &live, &confirmed), 0);
        assert_eq!(mru.len(), 1);
    }

    #[test]
    fn prune_mru_keeps_windows_of_pids_this_pass_could_not_confirm() {
        let now = Instant::now();
        let mut mru = MruMap::from([((7, 100), now), ((7, 101), now), ((8, 200), now)]);
        let live: HashSet<(i32, u32)> = [(8, 200)].into_iter().collect();
        let confirmed: HashSet<i32> = [8].into_iter().collect();
        let pruned = prune_mru(&mut mru, &live, &confirmed);
        assert_eq!(
            pruned, 0,
            "an AX failure or a partial answer is not proof the window is gone"
        );
        assert_eq!(mru.len(), 3);

        // Once the pass can confirm pid 7's window set, its dead keys go.
        let confirmed: HashSet<i32> = [7, 8].into_iter().collect();
        let pruned = prune_mru(&mut mru, &live, &confirmed);
        assert_eq!(pruned, 2);
        assert!(!mru.contains_key(&(7, 100)));
        assert!(!mru.contains_key(&(7, 101)));
        assert!(mru.contains_key(&(8, 200)));
    }

    #[test]
    fn remove_pid_mru_drops_only_terminated_process() {
        let now = Instant::now();
        let mut mru = MruMap::from([((1, 100), now), ((1, 101), now), ((2, 200), now)]);
        assert_eq!(remove_pid_mru(&mut mru, 1), 2);
        assert_eq!(mru, MruMap::from([((2, 200), now)]));
        assert_eq!(remove_pid_mru(&mut mru, 1), 0);
    }

    #[test]
    fn bump_window_mru_ignores_zero_cgwid() {
        // cgwid == 0 (pairing failed) is not recorded.
        let mut mru = MruMap::new();
        bump_window_mru(&mut mru, 1, 0);
        assert!(mru.is_empty());
        bump_window_mru(&mut mru, 1, 42);
        assert!(mru.contains_key(&(1, 42)));
    }

    // SMOKE_CELL=M1 -- read by scripts/smoke-runners.sh, which refuses a runner
    // without exactly one declaration. Enumerates windows through Accessibility only: it starts no app, places no window, captures nothing.
    #[test]
    #[ignore]
    fn collect_windows_smoke() {
        smoke_runner!("collect_windows_smoke", 1, {
            // Skip (not fail) when Accessibility is not granted.
            if !crate::ffi::has_accessibility_permission() {
                crate::smoke_verdict::report(
                    "collect_windows_smoke",
                    crate::smoke_verdict::Verdict::NotRun("Accessibility not granted".into()),
                );
                return;
            }
            let mut mru = MruMap::new();
            let wins = collect_windows(&mut mru);
            // With a GUI session we should see at least a few windows (usually >2).
            assert!(wins.len() >= 2, "expected >=2 windows, got {}", wins.len());
            // Invariant 1: (pid, window_id) globally unique.
            let mut seen: HashSet<(i32, u32)> = HashSet::new();
            for w in &wins {
                assert!(w.window_id != 0, "window_id must be nonzero");
                assert!(
                    seen.insert((w.pid, w.window_id)),
                    "duplicate window: pid={} wid={}",
                    w.pid,
                    w.window_id
                );
                assert!(!w.app_name.is_empty(), "app_name must not be empty");
            }
            // Invariant 2: the first window is marked active.
            assert!(wins[0].is_active);
            // Invariant 3: sorting relies on MRU — every display-list window must have an entry.
            // The converse (every MRU entry in the display list) does NOT hold: the frontmost
            // focused window is bumped via a separate system-API path and may be filtered out of
            // the display list by AX pairing, so a reverse assertion would flake spuriously.
            let all_have_mru = wins.iter().all(|w| mru.contains_key(&(w.pid, w.window_id)));
            assert!(
                all_have_mru,
                "some display windows lack MRU entries (sorting would fall back)"
            );
        });
    }
}
