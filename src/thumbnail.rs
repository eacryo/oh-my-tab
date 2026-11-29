//! Window thumbnails: capture window imagery via the private SkyLight API
//! `SLSHWCaptureWindowList`, cached in a **memory-only LRU** (deliberately never
//! written to disk -- plaintext screen content in ~/Library/Caches is a privacy
//! risk; BetterCmdTab/DockDoor likewise keep frames in RAM only). Five producers:
//! 1. startup pre-generation: enumerate every running app's standard windows
//! 2. resident listener: one AXObserver per PID watching kAXWindowCreatedNotification;
//!    a new window debounces 300ms (letting it finish initializing, avoiding a white
//!    flash) then pre-generates
//! 3. summon refresh: show_overlay enqueues missing windows and stale frames from the
//!    frontmost app in the visible slice plus prefetch margins; background apps retain
//!    their last-known-good frame, and results swap affected cards in place on the main thread
//! 4. activation refresh: after NSWorkspace resolves the focused window, capture it with a
//!    short delay so restored web content has time to redraw.
//! 5. focused prewarm: while the overlay is hidden, recapture only the current frontmost
//!    window at a low rate so video/dynamic pages are less stale at summon time.
//!
//! 6. blank-frame gating: WKWebView-based apps (Tauri/Electron et al.) render in a
//!    separate WebContent process; once the window stays in the background that process
//!    is suspended and WindowServer drops the content surface, so a capture degrades to
//!    "title bar (traffic lights) + solid white". Such frames are routed by scenario:
//!    - background + cached frame: dropped, keeping the last-known-good image (the
//!      upgrade to a real frame is one-way and never regresses)
//!    - background + empty cache: stored as a placeholder seed (beats an icon card;
//!      any frontmost capture upgrades it automatically)
//!    - frontmost: stored as-is (what the user literally sees)
//!    - still blank on an activation refresh: dropped with one delayed retry so the
//!      WebContent process gets time to redraw
//!    - appearance (light/dark) transition recaptures: blank overwrites too -- a
//!      stale-appearance frame amid the new theme looks worse than a placeholder
//!    - windows switched to via our own switcher: the activation refresh is let
//!      through at the backstop's silent exit; same-app window switches (no
//!      activation notification, 808 silenced) mint a token at raise time and
//!      schedule the refresh directly, so arriving refreshes the thumbnail
//! 7. WindowServer geometry transitions: defer captures during display/Space/window
//!    animations and retry with bounded backoff; the scheduler is process-wide and
//!    exits with the process.
//! 8. Off-screen windows: the private list call clips a window to the part that is visible on a
//!    display, so a window dragged past the edge used to show half of itself inside a frame sized
//!    for the whole one. A window that lies partly outside every display is captured through
//!    `CGWindowListCreateImage` instead (runtime-resolved: the SDK obsoletes it in macOS 15), with
//!    the private call as the fallback. A frame that still comes back clipped is counted as a
//!    degraded result, never presented as the complete window.
//!
//! Without the Screen Recording TCC permission the whole module sleeps and the
//! overlay keeps rendering icons only; granting permission mid-run resumes
//! automatically (the worker re-preflights before every capture) and re-runs the
//! startup prewarm batch, which the first pass had to skip while unauthorized.

use objc2::runtime::AnyObject;
use objc2::{class, msg_send, sel};
use std::cmp::{Ordering as CmpOrdering, Reverse};
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::c_void;
use std::ops::Range;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Condvar, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::ffi::{
    CFArrayGetCount, CFArrayGetValueAtIndex, CFRelease, CFRetain, CFStringCompare,
    CGBitmapContextCreate, CGBitmapContextCreateImage, CGBitmapContextGetData,
    CGColorSpaceCreateDeviceRGB, CGContextClearRect, CGContextDrawImage, CGDisplayBounds,
    CGGetActiveDisplayList, CGImageGetHeight, CGImageGetWidth, CGPreflightScreenCaptureAccess,
    CGRect, CGRequestScreenCaptureAccess, RetainedCf,
};
use crate::skylight;
use crate::{log_debug, log_info};

mod blank_frame;
mod cache;
pub(crate) use cache::ScopePass;
mod capture;
mod pregen;
mod smoke;
mod summon;
use blank_frame::*;
use cache::*;
use capture::*;
// The parent no longer calls summon directly (overlay does); the glob is test-only.
pub(crate) use pregen::{app_launched, app_terminated, backfill_after_permission_grant, start};
pub(crate) use smoke::smoke_offscreen_capture;
#[cfg(test)]
use summon::*;
// Entry points exposed to the rest of the crate (implemented in the child modules).
pub(crate) use cache::{
    cache_stats, clear_runtime_cache, forget_destroyed_window, frame_epoch, lookup_retained,
    touch_cached_frame,
};
pub(crate) use capture::{
    handle_ready_main, log_capture_metrics, start_focused_prewarm_worker,
    stop_focused_prewarm_worker, wake_capture_worker,
};
pub(crate) use summon::{
    refresh_for_display_change, refresh_for_summon, refresh_for_theme, refresh_selected_for_summon,
};

/// The Dock preview's capture epoch. A request enqueued for one panel carries the epoch it was
/// made under; the worker drops it before the capture call once the panel that asked has been
/// replaced, hidden or disabled. One process-wide counter is enough because only one Dock preview
/// panel exists at a time.
static DOCK_CAPTURE_EPOCH: AtomicU64 = AtomicU64::new(0);

/// The process generation the capture ledger holds for `pid` (see `request_frame`).
pub(crate) fn pid_generation_now(pid: i32) -> u64 {
    capture::pid_generation_now(pid)
}

/// The number of capture jobs currently running, for the preview's in-flight budget.
pub(crate) fn in_flight_count() -> usize {
    capture::in_flight_now()
}

/// Start a new Dock-preview capture epoch, invalidating every capture request enqueued by the
/// previous panel. Returns the new epoch for the requests this panel makes.
pub(crate) fn begin_dock_capture_epoch() -> u64 {
    DOCK_CAPTURE_EPOCH.fetch_add(1, Ordering::AcqRel) + 1
}

/// The epoch the Dock preview's pending requests are checked against.
pub(crate) fn current_dock_capture_epoch() -> u64 {
    DOCK_CAPTURE_EPOCH.load(Ordering::Acquire)
}

/// Request a window frame for the Dock preview. `capture_allowed()` is checked here so a session
/// without Screen Recording never queues work it cannot complete.
pub(crate) fn request_frame(
    pid: i32,
    wid: u32,
    target_px_h: u32,
    dock_ticket: u64,
    expected_generation: u64,
) -> bool {
    if !capture_allowed() {
        return false;
    }
    capture::request_dock_preview(pid, wid, target_px_h, dock_ticket, expected_generation)
}

/// Thumbnail cache key: (process id, CG window id). The pair guards against
/// recycled PIDs serving another window's frame.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(crate) struct ThumbKey {
    pub(crate) pid: i32,
    pub(crate) wid: u32,
}

// (dlopen/dlsym and the SkyLight connection loading live in skylight.rs; this module
// only keeps the capture symbol's type.)

type CGSConnectionID = u32;
/// Returns a CFArray of CGImageRefs; the caller owns the array (CFRelease it).
type CgsCaptureListFn =
    unsafe extern "C" fn(CGSConnectionID, *const u32, usize, u32) -> *const c_void;

/// CGSWindowCaptureOptions bits (mirroring DockDoor's PrivateApis.swift):
/// bestResolution = native retina pixels,
/// ignoreGlobalClipShape bypasses the global clip shape, fullSize dodges the
/// Stage Manager skew workaround.
const CGS_CAPTURE_BEST_RESOLUTION: u32 = 1 << 8;
const CGS_CAPTURE_IGNORE_GLOBAL_CLIP_SHAPE: u32 = 1 << 11;

static CGS_CAPTURE_LIST: LazyLock<Option<CgsCaptureListFn>> = LazyLock::new(|| unsafe {
    // Note: the public name CGSHWCCaptureWindowList is CoreGraphics's re-export of
    // SkyLight's internal _SLSHWCaptureWindowList; dlsym(SkyLight,
    // "CGSHWCCaptureWindowList") finds nothing (verified) -- SkyLight's native name
    // SLSHWCaptureWindowList must be used.
    skylight::load_private_symbol(skylight::SKYLIGHT_PATH, "SLSHWCaptureWindowList")
});

/// `CGWindowListCreateImage`: the full-window capture entry point, used only for a window that
/// lies partly outside every display (the private list call above clips such a window to the
/// part that is on screen). The SDK marks it deprecated in macOS 14 and obsoleted in macOS 15 in
/// favour of ScreenCaptureKit, so it is resolved at runtime -- `None` means the symbol is gone and
/// the private call keeps its incumbent behaviour instead of the app failing to launch.
type CgWindowListCreateImageFn = unsafe extern "C" fn(CGRect, u32, u32, u32) -> *const c_void;

/// kCGWindowListOptionIncludingWindow.
const K_CG_WINDOW_LIST_OPTION_INCLUDING_WINDOW: u32 = 1 << 3;
/// kCGWindowImageBoundsIgnoreFraming: the image covers the window's bounds, without the shadow.
const K_CG_WINDOW_IMAGE_BOUNDS_IGNORE_FRAMING: u32 = 1 << 0;

/// CGRectNull: `CGWindowListCreateImage` documents it as "use the bounding box of the specified
/// windows", which is what asks for the whole window rather than the on-screen part. It is the
/// infinity-origin null rect, not a zero rect (a zero rect would ask for nothing).
const CG_RECT_NULL: CGRect = CGRect {
    x: f64::INFINITY,
    y: f64::INFINITY,
    w: 0.0,
    h: 0.0,
};

static CG_WINDOW_LIST_CREATE_IMAGE: LazyLock<Option<CgWindowListCreateImageFn>> =
    LazyLock::new(|| unsafe { skylight::load_coregraphics_symbol("CGWindowListCreateImage") });

// The public-framework CG/CF externs and CGRect now live in ffi.rs; this module keeps
// only its private capture symbols.

/// kCGImageAlphaPremultipliedLast (RGBA with alpha in the last byte on LE).
const BITMAP_PREMULTIPLIED_LAST: u32 = 1;

static PERMISSION_PROMPTED: AtomicBool = AtomicBool::new(false);
/// Never checked / denied / granted: the denied -> granted transition mid-run needs the startup
/// prewarm re-run, the other transitions need nothing.
const PERMISSION_UNKNOWN: u8 = 0;
const PERMISSION_DENIED: u8 = 1;
const PERMISSION_ALLOWED: u8 = 2;
static LAST_CAPTURE_PERMISSION: AtomicU8 = AtomicU8::new(PERMISSION_UNKNOWN);

/// Whether an observation is a real denied -> granted flip. Permission already granted on the first
/// observation is not a flip (the startup batch runs with it in place), and a revocation has
/// nothing to warm.
fn is_permission_grant_transition(previous: u8, allowed: bool) -> bool {
    allowed && previous == PERMISSION_DENIED
}

fn report_capture_permission(allowed: bool) {
    let state = if allowed {
        PERMISSION_ALLOWED
    } else {
        PERMISSION_DENIED
    };
    let previous = LAST_CAPTURE_PERMISSION.swap(state, Ordering::Relaxed);
    if previous == state {
        return;
    }
    if allowed {
        log_info!("[thumb] Screen Recording permission available; thumbnail capture enabled");
        if is_permission_grant_transition(previous, allowed) {
            schedule_permission_backfill();
        }
    } else {
        log_info!("[thumb] Screen Recording permission unavailable; using icon-only presentation");
    }
}

/// Ask the main thread to re-run the startup prewarm batch: granting Screen Recording mid-run used
/// to leave the cache empty until each frame was requested at summon time. `capture_allowed()` is
/// called from the capture worker, the observer thread and main-thread ticks alike, and the batch
/// reads TAB_STATE's MRU snapshot, so it must run on the main thread. Always deferred, so it never
/// runs inside the capture preflight that observed the flip.
fn schedule_permission_backfill() {
    let Some(controller) = crate::CONTROLLER.lock().unwrap().map(|ptr| ptr.0) else {
        return;
    };
    unsafe {
        let _: () = msg_send![
            controller,
            performSelectorOnMainThread: sel!(thumbnailPermissionGranted:),
            withObject: std::ptr::null::<AnyObject>(),
            waitUntilDone: false
        ];
    }
}

/// Whether Screen Recording is granted (cheap preflight, safe to call often).
pub(crate) fn capture_allowed() -> bool {
    let allowed = unsafe { CGPreflightScreenCaptureAccess() };
    report_capture_permission(allowed);
    allowed
}

/// Start a collection pass's scope staging (collector thread). The caller that carries the pass
/// into a result takes it over with `take_current_scope_pass`; a caller that does not (a prewarm
/// pass) leaves it installed, and it is discarded by the next pass on that thread or by the
/// thread-local's destructor.
pub(crate) fn begin_scope_pass() {
    cache::begin_scope_pass();
}

/// Take ownership of the pass the calling thread is filling.
pub(crate) fn take_current_scope_pass() -> Option<cache::ScopePass> {
    cache::take_current_scope_pass()
}

/// Stage one window's observed scope; `Unknown` evidence is simply not staged.
pub(crate) fn stage_window_scope(pid: i32, wid: u32, on_other_desktop: bool) {
    cache::stage_window_scope(pid, wid, on_other_desktop);
}

/// Window keys the capture pipeline still tracks: frames it has cached plus jobs it has queued or
/// running. A window can have a frame or a job while it is not a card (a Dock-preview card, a
/// window that just left the card set), and the capture-time desktop re-check still needs a fresh
/// Space observation for it. The collector unions these keys into its membership request.
pub(crate) fn tracked_window_keys() -> Vec<(i32, u32)> {
    tracked_window_keys_with(capture::pending_window_keys, cache::cached_window_keys)
}

/// Read the queue before the cache. A finished job writes its frame into the cache *before* it
/// leaves `desired`, so this order sees a key being handed over on at least one of the two reads.
fn tracked_window_keys_with(
    pending: impl FnOnce() -> Vec<(i32, u32)>,
    cached: impl FnOnce() -> Vec<(i32, u32)>,
) -> Vec<(i32, u32)> {
    let mut keys = pending();
    keys.extend(cached());
    keys
}

/// Drop the other-desktop evidence for a window that no longer exists.
pub(crate) fn forget_window_scope(pid: i32, wid: u32) {
    cache::forget_window_scope(pid, wid);
}

/// Drop the other-desktop evidence for every window of an ended process.
pub(crate) fn forget_process_scope(pid: i32) {
    cache::forget_process_scope(pid);
}

/// Whether a frame for this window is already cached (diagnostics only).
pub(crate) fn frame_available(pid: i32, wid: u32) -> bool {
    cache::cached_frame_available(&ThumbKey { pid, wid })
}

/// Clear a window's render record when a card build starts.
pub(crate) fn clear_frame_rendered(pid: i32, wid: u32) {
    cache::clear_frame_rendered(&ThumbKey { pid, wid });
}

/// Record that a card actually rendered a thumbnail for this window (called by the card renderer
/// once the image view is attached).
pub(crate) fn note_frame_rendered(pid: i32, wid: u32) {
    cache::note_frame_rendered(ThumbKey { pid, wid });
}

/// Whether a card rendered a thumbnail for this window recently (diagnostics only). This is the
/// field that distinguishes "the cache has it" from "the card shows it".
pub(crate) fn frame_was_rendered(pid: i32, wid: u32) -> bool {
    cache::frame_was_rendered(&ThumbKey { pid, wid })
}

/// The last summon's capturable candidate set as (pid, CGWindowID) pairs, sorted. Published by the
/// A2 snapshot so a scenario can assert a window was never a capture candidate (a card on another
/// desktop must be absent) instead of trusting an eligibility flag.
pub(crate) fn e2e_summon_workset() -> Vec<(i32, u32)> {
    last_summon_workset_keys()
        .into_iter()
        .map(|key| (key.pid, key.wid))
        .collect()
}

/// Active request when unauthorized: the system prompt fires at most once per
/// launch; afterwards the module sleeps silently.
fn request_permission_once() {
    // GUI smoke runners drive real controls with nobody watching: never touch TCC there (the
    // onboarding smoke asserts this via `permission_prompted`).
    if crate::dev_flags::any_prefix("--smoke") {
        return;
    }
    if PERMISSION_PROMPTED.swap(true, Ordering::Relaxed) {
        return;
    }
    unsafe {
        CGRequestScreenCaptureAccess();
    }
}

/// Whether this process already asked the system for Screen Recording (the once-per-process guard
/// above). Read by the guide smoke test to assert that a test run never touches TCC.
pub(crate) fn permission_prompted() -> bool {
    PERMISSION_PROMPTED.load(Ordering::Relaxed)
}

/// Ask for Screen Recording because the user just asked for it: they picked thumbnail mode in the
/// guide, or pressed its grant button. Unlike the summon path this is not a background surprise,
/// and the request is what registers the app in System Settings' Screen Recording list (that list
/// otherwise stays empty until something asks, leaving the user to add the app by hand). The OS
/// throttles the actual dialog; this only bypasses our own once-per-process guard.
pub(crate) fn request_screen_recording_from_guide() {
    if capture_allowed() {
        return;
    }
    PERMISSION_PROMPTED.store(false, Ordering::Relaxed);
    request_permission_once();
}

/// Whether a cached frame is still fresh: within the TTL it is served as-is at
/// summon time (no recapture).
fn is_fresh(captured: Instant, now: Instant, ttl_ms: u128) -> bool {
    now.duration_since(captured).as_millis() < ttl_ms
}

/// Aspect-fit sizing: fit the content ENTIRELY inside the target box (long edge
/// fits, short edge letterboxed by the container background); returns the drawn
/// width/height (the caller centers it). Fit over cover: the user expects to see
/// the WHOLE window -- cover would crop the overflow.
pub(crate) fn fit_size(content_w: f64, content_h: f64, box_w: f64, box_h: f64) -> (f64, f64) {
    if content_w <= 0.0 || content_h <= 0.0 || box_w <= 0.0 || box_h <= 0.0 {
        return (box_w.max(0.0), box_h.max(0.0));
    }
    let s = (box_w / content_w).min(box_h / content_h);
    (content_w * s, content_h * s)
}

/// Target pixel size: proportional shrink to a max height (never upscale);
/// degenerate inputs pass through.
fn fit_target(src_w: u32, src_h: u32, max_h: u32) -> (u32, u32) {
    if src_w == 0 || src_h == 0 || max_h == 0 || src_h <= max_h {
        return (src_w, src_h);
    }
    let tw = ((src_w as u64 * max_h as u64) / src_h as u64).max(1) as u32;
    (tw, max_h)
}

/// Choose capture pixel height from this overlay's preview height in points and the target
/// screen's backing scale. Buckets avoid repeated upgrades from tiny layout changes; startup
/// pre-generation stays at 512px while summon-time demand may rise to 640/768/1024px.
/// Invalid inputs safely fall back to 512px.
pub(crate) fn target_px_height(preview_h_pt: f64, backing_scale: f64) -> u32 {
    if !preview_h_pt.is_finite()
        || !backing_scale.is_finite()
        || preview_h_pt <= 0.0
        || backing_scale <= 0.0
    {
        return BASE_TARGET_PX_H;
    }
    let required = (preview_h_pt * backing_scale).ceil() as u32;
    CAPTURE_HEIGHT_BUCKETS
        .iter()
        .copied()
        .find(|&bucket| bucket >= required)
        .unwrap_or(MAX_TARGET_PX_H)
}

/// Pure gating logic for activation refreshes (unit tests; runtime goes through
/// activation_capture_is_valid_now).
#[cfg(test)]
fn activation_capture_is_valid(
    pid: i32,
    activation_is_current: bool,
    frontmost_pid: Option<i32>,
) -> bool {
    activation_is_current && frontmost_pid == Some(pid)
}

/// Web content may resume later than its AppKit title bar when an app returns from the
/// background. Recheck the activation token and system frontmost PID after a delay before
/// replacing the last-known-good cache entry.
pub(crate) fn refresh_after_activation(pid: i32, wid: u32, activated_at: Instant) {
    if !crate::theme::thumbnails_enabled_setting() {
        return;
    }
    schedule_focused_prewarm(pid, wid);
    let pid_generation = CAPTURE_STATE.lock().unwrap().pid_generation(pid);
    // This entry point can skip the enqueue below (the activation may already be stale), so the
    // reclaim notice must be published here rather than left to a later enqueue that may not run.
    crate::thumbnail::pregen::reclaim_if_growth_pending();
    let _ = std::thread::Builder::new()
        .name("oh-my-tab-thumb-activation".into())
        .spawn(move || {
            std::thread::sleep(Duration::from_millis(ACTIVATION_CAPTURE_DELAY_MS));
            if activation_capture_is_valid_now(pid, activated_at) {
                let target_px_h = cached_target_px_height(pid, wid);
                let enqueued =
                    enqueue_activation_job(pid, wid, target_px_h, activated_at, pid_generation);
                log_debug!(
                    "[thumb] activation refresh: pid={} wid={} enqueued={} target_h={}",
                    pid,
                    wid,
                    enqueued,
                    target_px_h
                );
            } else {
                log_debug!(
                    "[thumb] activation refresh skipped: pid={} wid={} stale_or_background",
                    pid,
                    wid
                );
            }
        });
}

/// Arrival refresh for SAME-APP window switches: with the target app already
/// frontmost, raising one of its windows brings no new app-activation notification
/// (the app is already active) and its 808 is silenced as an own-focus echo, so the
/// activation-refresh chain never starts. Mint a fresh token at raise time and
/// schedule the activation refresh directly (still gated by the frontmost checks at
/// +350ms and by the blank retry). Cross-app switches fail the frontmost
/// precondition inside and keep using the notification-driven chain.
pub(crate) fn refresh_after_same_app_switch(pid: i32, wid: u32) {
    if !crate::theme::thumbnails_enabled_setting() {
        return;
    }
    if !pid_is_frontmost(pid) {
        return;
    }
    let activated_at = crate::window_collector::note_app_activated(pid);
    refresh_after_activation(pid, wid, activated_at);
}

/// The activation refresh still produced a blank frame: the WebContent process has
/// not finished restoring/redrawing. After ACTIVATION_BLANK_RETRY_MS one more
/// activation refresh runs (still gated on frontmost + current activation token).
/// Each activation chain retries at most once; the slot is released when a frame is
/// stored, the retry task terminates unsuccessfully, the retry is abandoned, or the
/// app terminates.
fn schedule_blank_activation_retry(job: CaptureJob) {
    let key = job.key;
    let Some(activated_at) = job.activation_at else {
        return;
    };
    let spawned = std::thread::Builder::new()
        .name("oh-my-tab-thumb-blank-retry".into())
        .spawn(move || {
            std::thread::sleep(Duration::from_millis(ACTIVATION_BLANK_RETRY_MS));
            if !activation_capture_is_valid_now(key.pid, activated_at) {
                PENDING_BLANK_RETRIES.lock().unwrap().remove(&key);
                log_debug!(
                    "[thumb] blank retry skipped (no longer frontmost) pid={} wid={}",
                    key.pid,
                    key.wid
                );
                return;
            }
            let target_px_h = cached_target_px_height(key.pid, key.wid);
            let pid_generation = CAPTURE_STATE.lock().unwrap().pid_generation(key.pid);
            crate::thumbnail::pregen::reclaim_if_growth_pending();
            let Some(result) =
                enqueue_blank_retry_job(key, target_px_h, activated_at, pid_generation)
            else {
                log_debug!(
                    "[thumb] blank retry skipped (slot cleared) pid={} wid={}",
                    key.pid,
                    key.wid
                );
                return;
            };
            // Distinguish an independent enqueue, a merge into a queued task, and a
            // dropped retry; the helper releases the slot for the last case.
            log_debug!(
                "[thumb] blank retry: pid={} wid={} result={:?} target_h={}",
                key.pid,
                key.wid,
                result,
                target_px_h
            );
        });
    if spawned.is_err() {
        PENDING_BLANK_RETRIES.lock().unwrap().remove(&key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    static FOCUSED_PREWARM_LIFECYCLE_TEST_LOCK: LazyLock<Mutex<()>> =
        LazyLock::new(|| Mutex::new(()));

    #[test]
    fn tracked_keys_read_the_queue_before_the_cache() {
        let order = std::cell::RefCell::new(Vec::new());
        let keys = tracked_window_keys_with(
            || {
                order.borrow_mut().push("pending");
                vec![(1, 7)]
            },
            || {
                order.borrow_mut().push("cache");
                vec![(2, 8)]
            },
        );
        assert_eq!(*order.borrow(), vec!["pending", "cache"]);
        assert_eq!(keys, vec![(1, 7), (2, 8)]);
    }

    #[test]
    fn only_a_denied_to_granted_flip_triggers_the_backfill() {
        // Granting after a denial is the case the startup batch could not cover.
        assert!(is_permission_grant_transition(PERMISSION_DENIED, true));
        // First observation already granted: the startup batch runs with it in place.
        assert!(!is_permission_grant_transition(PERMISSION_UNKNOWN, true));
        // Repeated observations and a revocation warm nothing.
        assert!(!is_permission_grant_transition(PERMISSION_ALLOWED, true));
        assert!(!is_permission_grant_transition(PERMISSION_ALLOWED, false));
        assert!(!is_permission_grant_transition(PERMISSION_DENIED, false));
    }

    #[test]
    fn focused_prewarm_failures_back_off_and_converge() {
        assert_eq!(focused_prewarm_failure_backoff(0), None);
        assert_eq!(
            focused_prewarm_failure_backoff(1),
            Some(Duration::from_millis(5_000))
        );
        assert_eq!(
            focused_prewarm_failure_backoff(2),
            Some(Duration::from_millis(10_000))
        );
        assert_eq!(focused_prewarm_failure_backoff(3), None);
        // Three consecutive failures clear the target in note_focused_prewarm_failure; there is
        // no seconds-scale infinite retry loop.
    }

    #[test]
    fn focused_prewarm_worker_cas_handoff_rejects_stale_cleanup() {
        let _guard = FOCUSED_PREWARM_LIFECYCLE_TEST_LOCK.lock().unwrap();
        let old_epoch = 41;
        let replacement_epoch = old_epoch + 1;
        FOCUSED_PREWARM_EPOCH.store(old_epoch, Ordering::Release);
        FOCUSED_PREWARM_WORKER_STARTED.store(false, Ordering::Release);
        FOCUSED_PREWARM_ACTIVE_GENERATION.store(0, Ordering::Release);

        assert!(claim_focused_prewarm_worker(old_epoch));
        assert!(!claim_focused_prewarm_worker(old_epoch));
        assert_eq!(
            FOCUSED_PREWARM_ACTIVE_GENERATION.load(Ordering::Acquire),
            old_epoch + 1
        );

        // Stop/re-enable advances the epoch; the old cleanup releases its slot and the real
        // restart decision hands ownership to exactly one replacement worker.
        FOCUSED_PREWARM_EPOCH.store(replacement_epoch, Ordering::Release);
        assert!(release_focused_prewarm_worker(old_epoch));
        assert_eq!(
            focused_prewarm_exit_action(old_epoch, replacement_epoch, true, true),
            FocusedPrewarmExitAction::Restart
        );
        assert!(claim_focused_prewarm_worker(replacement_epoch));

        // A late cleanup from the old generation cannot clear the replacement worker.
        assert!(!release_focused_prewarm_worker(old_epoch));
        assert!(FOCUSED_PREWARM_WORKER_STARTED.load(Ordering::Acquire));
        assert_eq!(
            FOCUSED_PREWARM_ACTIVE_GENERATION.load(Ordering::Acquire),
            replacement_epoch + 1
        );
        assert!(release_focused_prewarm_worker(replacement_epoch));
        assert!(!FOCUSED_PREWARM_WORKER_STARTED.load(Ordering::Acquire));
        assert_eq!(FOCUSED_PREWARM_ACTIVE_GENERATION.load(Ordering::Acquire), 0);
    }

    #[test]
    fn focused_prewarm_throttle_uses_cache_age_and_next_deadline() {
        let now = Instant::now();
        let due = now - Duration::from_millis(FOCUSED_PREWARM_INTERVAL_MS);
        let too_fresh = now - Duration::from_millis(FOCUSED_PREWARM_INTERVAL_MS - 1);
        assert!(focused_prewarm_due(now, None, due));
        assert!(focused_prewarm_due(now, Some(due), due));
        assert!(!focused_prewarm_due(now, Some(too_fresh), due));
        assert!(!focused_prewarm_due(
            now,
            Some(due),
            now + Duration::from_secs(1)
        ));
        assert_eq!(
            focused_prewarm_ready_at(Some(too_fresh), due),
            now + Duration::from_millis(1)
        );
        assert_eq!(
            focused_prewarm_ready_at(Some(due), now + Duration::from_secs(1)),
            now + Duration::from_secs(1)
        );
    }

    #[test]
    fn focused_prewarm_target_revision_rejects_an_old_enumeration() {
        let _guard = FOCUSED_PREWARM_LIFECYCLE_TEST_LOCK.lock().unwrap();
        let expected = FocusedPrewarmTarget {
            pid: 10,
            wid: 20,
            pid_generation: 3,
            target_revision: next_focused_prewarm_target_revision(),
            needs_resolution: false,
            consecutive_failures: 0,
            next_attempt: Instant::now(),
        };
        let mut replacement = expected.clone();
        replacement.wid = 21;
        replacement.target_revision = next_focused_prewarm_target_revision();
        *FOCUSED_PREWARM_TARGET.lock().unwrap() = Some(replacement.clone());

        assert!(update_focused_prewarm_target_if_current(&expected, 22).is_none());
        assert!(!focused_prewarm_revision_is_current(Some(
            expected.target_revision
        )));
        assert!(focused_prewarm_revision_is_current(Some(
            replacement.target_revision
        )));
        assert_eq!(
            FOCUSED_PREWARM_TARGET.lock().unwrap().as_ref(),
            Some(&replacement)
        );
        *FOCUSED_PREWARM_TARGET.lock().unwrap() = None;
    }

    #[test]
    fn clearing_focused_prewarm_target_invalidates_queued_job_revision() {
        let _guard = FOCUSED_PREWARM_LIFECYCLE_TEST_LOCK.lock().unwrap();
        let old_revision = next_focused_prewarm_target_revision();
        *FOCUSED_PREWARM_TARGET.lock().unwrap() = Some(FocusedPrewarmTarget {
            pid: 10,
            wid: 20,
            pid_generation: 3,
            target_revision: old_revision,
            needs_resolution: false,
            consecutive_failures: 0,
            next_attempt: Instant::now(),
        });

        assert!(focused_prewarm_revision_is_current(Some(old_revision)));
        assert!(invalidate_focused_prewarm_target(|_| true, "test-clear"));
        assert!(FOCUSED_PREWARM_TARGET.lock().unwrap().is_none());
        assert!(!focused_prewarm_revision_is_current(Some(old_revision)));
    }

    #[test]
    fn new_window_priority_beats_focused_prewarm() {
        let mut state = CaptureState::default();
        let prewarm = ThumbKey { pid: 10, wid: 20 };
        let new_window = ThumbKey { pid: 10, wid: 21 };
        assert!(state.request(prewarm, 512, CapturePriority::FocusedPrewarm));
        assert!(state.request(new_window, 512, CapturePriority::NewWindow));
        assert_eq!(state.take_next().unwrap().key, new_window);
    }

    #[test]
    fn geometry_plausibility_reports_independent_reasons() {
        assert_eq!(
            geometry_reject_reason(32, 32, None),
            Some(GeometryRejectReason::SourceTooSmall)
        );
        assert_eq!(
            geometry_reject_reason(1_000, 64, None),
            Some(GeometryRejectReason::SourceAspect)
        );
        assert_eq!(
            geometry_reject_reason(1_000, 500, Some((0.0, 0.0, 20.0, 100.0))),
            Some(GeometryRejectReason::ExpectedAspect)
        );
        assert_eq!(geometry_reject_reason(1_000, 500, None), None);
    }

    #[test]
    fn capture_state_coalesces_pending_and_in_flight_requests() {
        let mut state = CaptureState::default();
        let first = ThumbKey { pid: 10, wid: 20 };
        let other = ThumbKey { pid: 10, wid: 21 };

        // The same key registers once whether queued or in-flight; another window
        // remains independent.
        assert!(state.request(first, 512, CapturePriority::Startup));
        assert!(!state.request(first, 512, CapturePriority::Selected));
        assert!(state.request(other, 512, CapturePriority::Visible));
        let job = state.take_next().unwrap();
        assert_eq!(job.key, first);
        assert_eq!(job.priority, CapturePriority::Selected);
        assert_eq!(job.target_px_h, 512);
    }

    #[test]
    fn capture_state_defers_background_jobs_during_interaction() {
        let mut state = CaptureState::default();
        let startup = ThumbKey { pid: 10, wid: 20 };
        let visible = ThumbKey { pid: 10, wid: 21 };

        assert!(state.request(startup, 512, CapturePriority::Startup));
        assert!(state.request(visible, 512, CapturePriority::Visible));

        let job = state.take_next_for(true).unwrap();
        assert_eq!(job.key, visible);
        assert!(state.take_next_for(true).is_none());
        assert_eq!(state.take_next_for(false).unwrap().key, startup);
    }

    #[test]
    fn capture_state_preserves_a_higher_request_arriving_in_flight() {
        let mut state = CaptureState::default();
        let key = ThumbKey { pid: 10, wid: 20 };

        assert!(state.request(key, 512, CapturePriority::Startup));
        let low = state.take_next().unwrap();
        // A high-DPI display appears after the low-res job starts: merge without a duplicate
        // queue item; finishing 512 returns 640 for an automatic follow-up. The key is released
        // only after the high-res capture finishes.
        assert!(!state.request(key, 640, CapturePriority::Selected));
        assert!(state.finish(low));
        let high = state.take_next().unwrap();
        assert_eq!(high.target_px_h, 640);
        assert_eq!(high.priority, CapturePriority::Selected);
        assert!(!state.finish(high));
        assert!(state.take_next().is_none());
    }

    #[test]
    fn capture_state_retries_an_in_flight_job_after_priority_promotion() {
        let mut state = CaptureState::default();
        let key = ThumbKey { pid: 10, wid: 20 };

        assert!(state.request(key, 512, CapturePriority::Startup));
        let startup = state.take_next().unwrap();
        assert!(!state.request(key, 512, CapturePriority::Activation));
        assert!(state.finish(startup));
        let activation = state.take_next().unwrap();
        assert_eq!(activation.target_px_h, 512);
        assert_eq!(activation.priority, CapturePriority::Activation);
    }

    #[test]
    fn capture_state_defers_geometry_transition_and_retrieves_same_job() {
        let mut state = CaptureState::default();
        let key = ThumbKey { pid: 10, wid: 20 };
        let now = Instant::now();

        assert!(state.request(key, 640, CapturePriority::Visible));
        let job = state.take_next_for_at(false, now).unwrap();
        let deadline = match state.defer_geometry_transition(job, now) {
            GeometryDeferResult::Deferred(deadline) => deadline,
            result => panic!("unexpected defer result: {result:?}"),
        };
        assert!(state.is_current(job));
        assert_eq!(
            state.desired.get(&key).unwrap().ready_since,
            deadline.deadline
        );

        // A not-yet-due geometry retry must not block other ready work; once due it keeps
        // the original token and PID generation.
        let other = ThumbKey { pid: 10, wid: 21 };
        assert!(state.request(other, 640, CapturePriority::Visible));
        let ready = state.take_next_for_at(false, now).unwrap();
        assert_eq!(ready.key, other);
        assert!(!state.finish(ready));
        assert!(state.take_next_for_at(false, now).is_none());
        let retry = state.take_next_for_at(false, deadline.deadline).unwrap();
        assert_eq!(retry.key, job.key);
        assert_eq!(retry.token, job.token);
        assert_eq!(retry.pid_generation, job.pid_generation);
        assert_eq!(retry.enqueued_at, job.enqueued_at);
        assert_eq!(retry.ready_since, deadline.deadline);
        assert!(!state.finish(retry));
    }

    #[test]
    fn capture_state_retries_a_space_transition_job_at_the_settle_deadline() {
        let mut state = CaptureState::default();
        let key = ThumbKey { pid: 10, wid: 20 };
        let now = Instant::now();
        let settle_deadline = now + Duration::from_millis(400);

        assert!(state.request(key, 640, CapturePriority::Visible));
        let job = state.take_next_for_at(false, now).unwrap();
        let retry_deadline = match state.defer_space_transition(job, now, settle_deadline) {
            GeometryDeferResult::Deferred(deadline) => deadline.deadline,
            result => panic!("unexpected defer result: {result:?}"),
        };
        assert_eq!(retry_deadline, settle_deadline);
        assert!(state
            .take_next_for_at(false, settle_deadline - Duration::from_millis(1))
            .is_none());
        let retry = state.take_next_for_at(false, settle_deadline).unwrap();
        assert_eq!(retry.token, job.token);
    }

    #[test]
    fn capture_state_does_not_revive_stale_or_cancelled_geometry_job() {
        let key = ThumbKey { pid: 10, wid: 20 };

        let mut stale_state = CaptureState::default();
        assert!(stale_state.request(key, 512, CapturePriority::Visible));
        let stale_job = stale_state.take_next().unwrap();
        stale_state.cancel_all();
        assert_eq!(
            stale_state.defer_geometry_transition(stale_job, Instant::now()),
            GeometryDeferResult::Stale
        );
        assert!(stale_state.take_next().is_none());

        let mut cancelled_state = CaptureState::default();
        assert!(cancelled_state.request(key, 512, CapturePriority::Visible));
        let cancelled_job = cancelled_state.take_next().unwrap();
        cancelled_state.cancel_pid(key.pid);
        assert_eq!(
            cancelled_state.defer_geometry_transition(cancelled_job, Instant::now()),
            GeometryDeferResult::Stale
        );
        assert!(cancelled_state.take_next().is_none());
    }

    #[test]
    fn normalized_presentation_center_matches_public_bounds_for_offset_displays() {
        let identity = skylight::CGAffineTransform {
            a: 1.0,
            b: 0.0,
            c: 0.0,
            d: 1.0,
            tx: 0.0,
            ty: 0.0,
        };
        let cases = [
            ((265.0, 144.0, 940.0, 701.0), (-265.0, -144.0)),
            // Left-hand secondary display: public x is negative while presentation x is positive.
            ((-1600.0, 144.0, 940.0, 701.0), (1600.0, -144.0)),
            // A vertical display covering both negative and positive y.
            ((-900.0, -1200.0, 940.0, 701.0), (900.0, 1200.0)),
            ((265.0, 1200.0, 940.0, 701.0), (-265.0, -1200.0)),
        ];

        for (public_bounds, (presentation_x, presentation_y)) in cases {
            let presentation_bounds = CGRect {
                x: presentation_x,
                y: presentation_y,
                w: public_bounds.2,
                h: public_bounds.3,
            };
            let residual = normalized_center_residual(public_bounds, presentation_bounds);
            assert!(residual.0.abs() < 0.001, "x residual={:?}", residual);
            assert!(residual.1.abs() < 0.001, "y residual={:?}", residual);
            assert!(!center_shift_exceeds(public_bounds, residual));
            assert!(geometry_anomaly(public_bounds, identity, presentation_bounds).is_none());
        }
    }

    #[test]
    fn normalized_center_residual_detects_real_motion_and_handles_size_change() {
        let public_bounds = (265.0, 144.0, 940.0, 701.0);
        let shifted = CGRect {
            x: -515.0,
            y: -144.0,
            w: 940.0,
            h: 701.0,
        };
        let residual = normalized_center_residual(public_bounds, shifted);
        assert_eq!(residual, (250.0, 0.0));
        assert!(center_shift_exceeds(public_bounds, residual));
        let identity = skylight::CGAffineTransform {
            a: 1.0,
            b: 0.0,
            c: 0.0,
            d: 1.0,
            tx: 0.0,
            ty: 0.0,
        };
        let anomaly = geometry_anomaly(public_bounds, identity, shifted).unwrap();
        assert!(anomaly.center_shift);
        assert_eq!(anomaly.center_residual, residual);

        // A small presentation-size change moves the center by half the size delta and
        // should remain below the existing relative/absolute threshold.
        let resized = CGRect {
            x: -265.0,
            y: -144.0,
            w: 1_100.0,
            h: 701.0,
        };
        let resize_residual = normalized_center_residual(public_bounds, resized);
        assert_eq!(resize_residual, (80.0, 0.0));
        assert!(!center_shift_exceeds(public_bounds, resize_residual));
    }

    #[test]
    fn geometry_anomaly_reasons_keep_clipping_guard_independent() {
        let public_bounds = (0.0, 33.0, 960.0, 640.0);
        let clipped = CGRect {
            x: -280.0,
            y: -253.0,
            w: 400.0,
            h: 200.0,
        };
        let residual = normalized_center_residual(public_bounds, clipped);
        assert!(!center_shift_exceeds(public_bounds, residual));
        assert!(presentation_is_heavily_clipped(public_bounds, clipped));
        let identity = skylight::CGAffineTransform {
            a: 1.0,
            b: 0.0,
            c: 0.0,
            d: 1.0,
            tx: 0.0,
            ty: 0.0,
        };
        let anomaly = geometry_anomaly(public_bounds, identity, clipped).unwrap();
        assert!(!anomaly.center_shift);
        assert!(anomaly.heavily_clipped);
    }

    /// The window that reported the defect: 1470x923 with its bottom 500pt below a 1920x1080
    /// display. The private list call returns the visible 1470x423 part, which the card used to
    /// show inside a frame sized for the whole window.
    #[test]
    fn a_window_hanging_past_the_display_needs_the_full_window_path() {
        let window = (235.0, 657.0, 1470.0, 923.0);
        let display = (0.0, 0.0, 1920.0, 1080.0);
        assert_eq!(
            window_extent(Some(window), Some(&[display])),
            WindowExtent::PartlyOffScreen
        );
        // The private call's frame (the visible 1470x423 at 2x) is not the window's shape...
        assert_eq!(
            capture_matches_window_aspect(2940, 846, window),
            Some(false)
        );
        // ...while the full-window frame (1470x923 at 2x) is.
        assert_eq!(
            capture_matches_window_aspect(2940, 1846, window),
            Some(true)
        );
    }

    #[test]
    fn a_window_is_fully_on_screen_only_when_the_display_union_covers_it() {
        let left = (0.0, 0.0, 1000.0, 1000.0);
        let right = (2000.0, 0.0, 1000.0, 1000.0);
        // Contained by one display.
        assert_eq!(
            rect_covered_by_rects((100.0, 100.0, 400.0, 300.0), &[left, right]),
            Some(true)
        );
        // Straddles two adjacent displays: no single display contains it, the union does.
        let adjacent = [(0.0, 0.0, 1000.0, 1000.0), (1000.0, 0.0, 1000.0, 1000.0)];
        assert_eq!(
            rect_covered_by_rects((900.0, 100.0, 200.0, 300.0), &adjacent),
            Some(true)
        );
        // Inside the bounding box of two displays but in the gap between them: the bounding box
        // would answer "covered", the real union does not.
        assert_eq!(
            rect_covered_by_rects((900.0, 100.0, 300.0, 200.0), &[left, right]),
            Some(false)
        );
        // Hanging past the bottom edge.
        assert_eq!(
            rect_covered_by_rects((100.0, 900.0, 400.0, 300.0), &[left]),
            Some(false)
        );
        // Hanging past the bottom of one display but covered by a display below it.
        let below = (0.0, 1000.0, 1000.0, 1000.0);
        assert_eq!(
            rect_covered_by_rects((100.0, 900.0, 400.0, 300.0), &[left, below]),
            Some(true)
        );
        // A window larger than every display.
        assert_eq!(
            rect_covered_by_rects((-10.0, -10.0, 1200.0, 1200.0), &[left]),
            Some(false)
        );
        // Displays entirely outside the window cover none of it.
        assert_eq!(
            rect_covered_by_rects(
                (0.0, 0.0, 100.0, 100.0),
                &[(-300.0, 0.0, 100.0, 100.0), (200.0, 0.0, 100.0, 100.0)]
            ),
            Some(false)
        );
        // Degenerate inputs cannot decide.
        assert_eq!(rect_covered_by_rects((0.0, 0.0, 0.0, 100.0), &[left]), None);
        assert_eq!(
            rect_covered_by_rects((f64::NAN, 0.0, 10.0, 10.0), &[left]),
            None
        );
        assert_eq!(rect_covered_by_rects((0.0, 0.0, 10.0, 10.0), &[]), None);
    }

    #[test]
    fn an_unreadable_extent_keeps_the_incumbent_path() {
        let display = (0.0, 0.0, 1920.0, 1080.0);
        assert_eq!(window_extent(None, Some(&[display])), WindowExtent::Unknown);
        assert_eq!(
            window_extent(Some((0.0, 0.0, 100.0, 100.0)), None),
            WindowExtent::Unknown
        );
        assert_eq!(
            window_extent(Some((0.0, 0.0, 100.0, 100.0)), Some(&[display])),
            WindowExtent::FullyOnScreen
        );
    }

    #[test]
    fn the_full_window_aspect_check_tolerates_a_resize_but_not_a_clipped_frame() {
        let window = (0.0, 0.0, 1600.0, 1000.0); // aspect 1.6
        assert_eq!(
            capture_matches_window_aspect(1600, 1000, window),
            Some(true)
        );
        // 10% wider than the window: inside the tolerance (a resize during the capture).
        assert_eq!(
            capture_matches_window_aspect(1760, 1000, window),
            Some(true)
        );
        // Half the window: far outside it.
        assert_eq!(
            capture_matches_window_aspect(1600, 500, window),
            Some(false)
        );
        // A taller-than-wide clip of the same window.
        assert_eq!(
            capture_matches_window_aspect(800, 1000, window),
            Some(false)
        );
        // Unusable inputs have no verdict.
        assert_eq!(capture_matches_window_aspect(0, 1000, window), None);
        assert_eq!(
            capture_matches_window_aspect(1600, 1000, (0.0, 0.0, 0.0, 0.0)),
            None
        );
    }

    #[test]
    fn target_specific_snapshot_ignores_stable_offset_and_defers_real_target() {
        let public_bounds = (265.0, 144.0, 940.0, 701.0);
        let stable_presentation = CGRect {
            x: -265.0,
            y: -144.0,
            w: 940.0,
            h: 701.0,
        };
        let identity = skylight::CGAffineTransform {
            a: 1.0,
            b: 0.0,
            c: 0.0,
            d: 1.0,
            tx: 0.0,
            ty: 0.0,
        };
        assert!(geometry_anomaly(public_bounds, identity, stable_presentation).is_none());
        let stable_snapshot = GeometryProbeSnapshot::default();
        assert!(!geometry_capture_should_defer(&stable_snapshot, 194));

        let moving_presentation = CGRect {
            x: -515.0,
            y: stable_presentation.y,
            w: stable_presentation.w,
            h: stable_presentation.h,
        };
        let anomaly = geometry_anomaly(public_bounds, identity, moving_presentation).unwrap();
        let moving_snapshot = GeometryProbeSnapshot {
            abnormal_windows: HashSet::from([194]),
            abnormal_details: HashMap::from([(194, anomaly)]),
            ..GeometryProbeSnapshot::default()
        };
        assert!(geometry_capture_should_defer(&moving_snapshot, 194));
        assert!(!geometry_capture_should_defer(&moving_snapshot, 10));
    }

    #[test]
    fn geometry_probe_leaves_after_two_consecutive_normal_samples() {
        let mut state = GeometryTransitionProbeState::default();
        let signature = [10, 20];

        assert_eq!(
            update_geometry_probe_state(&mut state, &signature, 2),
            GeometryProbeTransition::Activated
        );
        assert!(state.active);
        assert_eq!(
            update_geometry_probe_state(&mut state, &signature, 1),
            GeometryProbeTransition::None
        );
        assert!(state.active);
        assert_eq!(
            update_geometry_probe_state(&mut state, &signature, 1),
            GeometryProbeTransition::Deactivated
        );
        assert!(!state.active);
    }

    #[test]
    fn geometry_probe_keeps_lone_abnormal_target_guarded_after_global_exit() {
        let mut state = GeometryTransitionProbeState::default();
        let signature = [10, 20];
        assert_eq!(
            update_geometry_probe_state(&mut state, &signature, 2),
            GeometryProbeTransition::Activated
        );
        assert_eq!(
            update_geometry_probe_state(&mut state, &signature, 1),
            GeometryProbeTransition::None
        );
        assert_eq!(
            update_geometry_probe_state(&mut state, &signature, 1),
            GeometryProbeTransition::Deactivated
        );
        let snapshot = GeometryProbeSnapshot {
            active: state.active,
            abnormal_windows: HashSet::from([20]),
            abnormal_details: HashMap::from([(
                20,
                GeometryAnomaly {
                    center_residual: (250.0, 0.0),
                    center_shift: true,
                    ..GeometryAnomaly::default()
                },
            )]),
        };
        assert!(geometry_capture_should_defer(&snapshot, 20));
        assert!(!geometry_capture_should_defer(&snapshot, 10));
    }

    #[test]
    fn geometry_retry_budget_is_bounded_and_fresh_request_can_reenter() {
        let mut state = CaptureState::default();
        let key = ThumbKey { pid: 10, wid: 20 };
        let mut now = Instant::now();
        assert!(state.request(key, 512, CapturePriority::Visible));

        for attempt in 0..GEOMETRY_RETRY_MAX_ATTEMPTS {
            let job = state.take_next_for_at(false, now).unwrap();
            let deferred = state.defer_geometry_transition(job, now);
            let deadline = match deferred {
                GeometryDeferResult::Deferred(deadline) => deadline,
                result => panic!("attempt {attempt} unexpectedly returned {result:?}"),
            };
            assert_eq!(
                deadline.deadline.duration_since(now),
                geometry_retry_delay(attempt)
            );
            assert!(state.take_next_for_at(false, now).is_none());
            now = deadline.deadline;
        }

        let exhausted_job = state.take_next_for_at(false, now).unwrap();
        assert_eq!(
            state.defer_geometry_transition(exhausted_job, now),
            GeometryDeferResult::Exhausted
        );
        assert!(state.take_next_for_at(false, now).is_none());
        assert!(state.request(key, 512, CapturePriority::Selected));
        assert!(state.take_next_for_at(false, now).is_some());
    }

    #[test]
    fn geometry_retry_heap_keeps_later_deadlines_after_earlier_wake() {
        let now = Instant::now();
        let later = GeometryRetryDeadline {
            deadline: now + Duration::from_secs(2),
            sequence: 2,
            attempt: 2,
        };
        let earlier = GeometryRetryDeadline {
            deadline: now + Duration::from_millis(300),
            sequence: 1,
            attempt: 1,
        };
        let mut heap = std::collections::BinaryHeap::new();
        heap.push(later);
        heap.push(earlier);
        assert_eq!(heap.pop().unwrap().sequence, 1);
        assert_eq!(heap.pop().unwrap().sequence, 2);
    }

    #[test]
    fn geometry_retry_scheduler_wakes_earlier_and_later_deadlines_and_exits_on_disconnect() {
        let (deadline_tx, deadline_rx) = flume::unbounded();
        let (job_tx, job_rx) = flume::bounded(1);
        let scheduler =
            std::thread::spawn(move || run_geometry_retry_scheduler(deadline_rx, job_tx));
        let now = Instant::now();
        deadline_tx
            .send(GeometryRetryDeadline {
                deadline: now + Duration::from_millis(350),
                sequence: 2,
                attempt: 2,
            })
            .unwrap();
        deadline_tx
            .send(GeometryRetryDeadline {
                deadline: now + Duration::from_millis(100),
                sequence: 1,
                attempt: 1,
            })
            .unwrap();

        assert!(job_rx.recv_timeout(Duration::from_secs(2)).is_ok());
        assert!(job_rx.recv_timeout(Duration::from_secs(2)).is_ok());
        drop(deadline_tx);
        scheduler.join().unwrap();
    }

    #[test]
    fn geometry_retry_deadline_eq_matches_ordering_equality() {
        let now = Instant::now();
        let same = GeometryRetryDeadline {
            deadline: now,
            sequence: 7,
            attempt: 1,
        };
        let same_ordering = GeometryRetryDeadline {
            deadline: now,
            sequence: 7,
            attempt: 4,
        };
        let different_deadline = GeometryRetryDeadline {
            deadline: now + Duration::from_millis(1),
            sequence: 7,
            attempt: 1,
        };
        assert_eq!(same, same_ordering);
        assert_eq!(same.cmp(&same_ordering), CmpOrdering::Equal);
        assert_ne!(same, different_deadline);
        assert_ne!(same.cmp(&different_deadline), CmpOrdering::Equal);
    }

    #[test]
    fn finishing_geometry_retry_follow_up_resets_retry_budget() {
        let mut state = CaptureState::default();
        let key = ThumbKey { pid: 10, wid: 20 };
        let now = Instant::now();
        assert!(state.request(key, 512, CapturePriority::Visible));
        let first = state.take_next_for_at(false, now).unwrap();
        let deadline = match state.defer_geometry_transition(first, now) {
            GeometryDeferResult::Deferred(deadline) => deadline.deadline,
            result => panic!("unexpected defer result: {result:?}"),
        };
        let retry = state.take_next_for_at(false, deadline).unwrap();
        assert!(!state.request(key, 640, CapturePriority::Selected));
        let before_finish = Instant::now();
        assert!(state.finish(retry));

        let pending = state.desired.get(&key).unwrap();
        assert_eq!(pending.geometry_retry_not_before, None);
        assert_eq!(pending.geometry_retry_attempts, 0);
        assert_eq!(pending.geometry_retry_started_at, None);
        assert!(pending.ready_since >= before_finish);
        let follow_up = state.take_next_for_at(false, deadline).unwrap();
        assert_eq!(follow_up.target_px_h, 640);
    }

    #[test]
    fn capture_state_preserves_new_activation_freshness_independent_of_priority() {
        let mut state = CaptureState::default();
        let key = ThumbKey { pid: 10, wid: 20 };
        let gen = state.pid_generation(key.pid);
        let first_activation = Instant::now();
        let later_activation = first_activation + Duration::from_millis(1);

        assert_eq!(
            state.request_activation(key, 512, first_activation, gen),
            ActivationRequestResult::Enqueued
        );
        let first = state.take_next().unwrap();
        assert_eq!(
            state.request_activation(key, 512, later_activation, gen),
            ActivationRequestResult::Merged { running: true }
        );
        assert!(state.finish(first));
        let later = state.take_next().unwrap();
        assert_eq!(later.activation_at, Some(later_activation));

        // An explicit selection is an independent user demand and clears old activation
        // gating; the state change still schedules a follow-up instead of being swallowed.
        assert!(!state.request(key, 512, CapturePriority::Selected));
        assert!(state.finish(later));
        let selected = state.take_next().unwrap();
        assert_eq!(selected.priority, CapturePriority::Selected);
        assert_eq!(selected.activation_at, None);
    }

    #[test]
    fn visible_capture_range_adds_bounded_prefetch_margins() {
        assert_eq!(capture_range_for_visible(Some(10..20), 40), 6..24);
        assert_eq!(capture_range_for_visible(Some(0..5), 40), 0..9);
        assert_eq!(capture_range_for_visible(Some(36..40), 40), 32..40);
        assert_eq!(capture_range_for_visible(None, 40), 0..40);
        assert_eq!(capture_range_for_visible(Some(50..60), 40), 36..40);
    }

    #[test]
    fn capture_state_finish_allows_failed_job_to_retry() {
        let mut state = CaptureState::default();
        let key = ThumbKey { pid: 10, wid: 20 };

        assert!(state.request(key, 512, CapturePriority::Startup));
        let job = state.take_next().unwrap();
        // The worker calls finish after success, failure, or a permission skip;
        // the next summon can then retry.
        assert!(!state.finish(job));
        assert!(state.request(key, 512, CapturePriority::Startup));
    }

    #[test]
    fn capture_state_cancels_queued_and_in_flight_jobs_by_pid_generation() {
        let mut state = CaptureState::default();
        let running_key = ThumbKey { pid: 10, wid: 20 };
        let queued_key = ThumbKey { pid: 10, wid: 21 };
        assert!(state.request(running_key, 512, CapturePriority::Visible));
        assert!(state.request(queued_key, 512, CapturePriority::Startup));
        let running = state.take_next().unwrap();
        assert!(state.is_current(running));

        state.cancel_pid(10);
        assert!(!state.is_current(running));
        assert!(state.take_next().is_none());
        assert!(!state.request(running_key, 640, CapturePriority::Selected));

        // Only launch reactivates the PID; a delayed producer carrying the old generation
        // must still be rejected, and finishing the old job cannot remove the new request.
        let old_generation = running.pid_generation;
        state.activate_pid(10);
        assert!(!state.request_for_generation(
            running_key,
            512,
            CapturePriority::NewWindow,
            old_generation,
            false,
            None
        ));
        assert!(state.request(running_key, 640, CapturePriority::Selected));
        assert!(!state.finish(running));
        let replacement = state.take_next().unwrap();
        assert_eq!(replacement.target_px_h, 640);
        assert!(state.is_current(replacement));
    }

    #[test]
    fn capture_state_invalidates_queued_and_in_flight_jobs_by_window() {
        let mut state = CaptureState::default();
        let running_key = ThumbKey { pid: 10, wid: 20 };
        let queued_key = ThumbKey { pid: 10, wid: 21 };
        assert!(state.request(running_key, 512, CapturePriority::Visible));
        assert!(state.request(queued_key, 512, CapturePriority::Startup));
        let running = state.take_next().unwrap();
        assert!(state.is_current(running));

        assert!(state.invalidate_window(running_key));
        assert!(!state.is_current(running));
        assert!(state.take_next().is_some());
        assert!(state.invalidate_window(queued_key));
        assert!(state.take_next().is_none());
        assert!(!state.invalidate_window(running_key));
    }

    #[test]
    fn cancel_all_invalidates_queued_and_running_jobs() {
        let mut state = CaptureState::default();
        let key = ThumbKey { pid: 10, wid: 20 };
        assert!(state.request(key, 512, CapturePriority::Visible));
        let job = state.take_next().unwrap();
        assert!(state.is_current(job));

        state.cancel_all();
        assert!(!state.is_current(job));
        assert!(state.take_next().is_none());
    }

    #[test]
    fn lru_evicts_by_count_and_returns_victims() {
        let mut lru: Lru<(i32, u32), u64> = Lru::new(2, u64::MAX, |v| *v);
        lru.put((1, 1), 10);
        lru.put((1, 2), 20);
        assert_eq!(lru.len(), 2);
        // A third insert evicts the oldest entry.
        let evicted = lru.put((1, 3), 30);
        assert_eq!(evicted, vec![10]);
        assert_eq!(lru.len(), 2);
        assert!(lru.get(&(1, 1)).is_none());
        assert!(lru.get(&(1, 2)).is_some());
        assert!(lru.get(&(1, 3)).is_some());
    }

    #[test]
    fn lru_read_touch_refreshes_recency() {
        let mut lru: Lru<(i32, u32), u64> = Lru::new(2, u64::MAX, |v| *v);
        lru.put((1, 1), 10);
        lru.put((1, 2), 20);
        // Reading (1,1) makes it most-recent; the next insert must evict (1,2).
        assert_eq!(lru.get(&(1, 1)), Some(10));
        let evicted = lru.put((1, 3), 30);
        assert_eq!(evicted, vec![20]);
        assert!(lru.get(&(1, 1)).is_some());
    }

    #[test]
    fn lru_peek_preserves_recency_and_tracks_cost_incrementally() {
        let mut lru: Lru<u32, u64> = Lru::new(2, 30, |v| *v);
        lru.put(1, 10);
        lru.put(2, 12);
        assert_eq!(lru.peek(&1), Some(10));

        // peek reads metadata without moving oldest key 1 to the back; replacing a
        // value must also adjust the running total cost.
        assert_eq!(lru.put(3, 8), vec![10]);
        assert_eq!(lru.put(2, 20), vec![12]);
        assert_eq!(lru.put(4, 6), vec![8]);
        assert!(lru.peek(&2).is_some());
        assert!(lru.peek(&3).is_none());
        assert!(lru.peek(&4).is_some());
    }

    #[test]
    fn lru_put_same_key_moves_and_reports_old_value() {
        let mut lru: Lru<(i32, u32), u64> = Lru::new(3, u64::MAX, |v| *v);
        lru.put((1, 1), 10);
        lru.put((1, 2), 20);
        lru.put((1, 3), 30);
        // Updating an existing key returns the old value for release, moves it to
        // the back, and consumes no extra capacity.
        let evicted = lru.put((1, 2), 99);
        assert_eq!(evicted, vec![20]);
        assert_eq!(lru.len(), 3);
        let evicted = lru.put((1, 4), 40);
        // (1,2) was moved to the back; the count overrun evicts the oldest, (1,1).
        assert_eq!(evicted, vec![10]);
        assert!(lru.get(&(1, 1)).is_none());
        assert!(lru.get(&(1, 3)).is_some());
        assert_eq!(lru.get(&(1, 2)), Some(99));
    }

    #[test]
    fn lru_cost_budget_drives_eviction() {
        // Cost budget 15: the newest frame is protected; each insert evicts only
        // the previous frame (an over-budget single frame keeps the newest).
        let mut lru: Lru<u32, u64> = Lru::new(100, 15, |v| *v);
        lru.put(1, 10);
        let evicted = lru.put(2, 20);
        assert_eq!(evicted, vec![10]);
        let evicted = lru.put(3, 30);
        assert_eq!(evicted, vec![20]);
        assert!(lru.get(&3).is_some());
        assert!(lru.get(&1).is_none());
        assert!(lru.get(&2).is_none());
    }

    #[test]
    fn lru_detailed_insert_reports_capacity_eviction_without_replacement() {
        let mut lru: Lru<u32, u64> = Lru::new(2, u64::MAX, |v| *v);
        lru.put_detailed(1, 10);
        lru.put_detailed(2, 20);
        let result = lru.put_detailed(3, 30);

        assert_eq!(result.key, 3);
        assert_eq!(result.cost, 30);
        assert_eq!(result.operation, LruPutOperation::Insert);
        assert!(result.replaced.is_none());
        assert_eq!(result.evicted, vec![(1, 10)]);
        assert!(result.count_over_limit);
        assert!(!result.cost_over_limit);
    }

    #[test]
    fn lru_detailed_replacement_can_evict_for_increased_cost() {
        let mut lru: Lru<u32, u64> = Lru::new(3, 30, |v| *v);
        lru.put_detailed(1, 10);
        lru.put_detailed(2, 10);
        let result = lru.put_detailed(1, 25);

        assert_eq!(result.operation, LruPutOperation::Replace);
        assert_eq!(result.replaced_cost, Some(10));
        assert_eq!(result.replaced, Some(10));
        assert_eq!(result.evicted, vec![(2, 10)]);
        assert!(!result.count_over_limit);
        assert!(result.cost_over_limit);
        assert_eq!(lru.get(&1), Some(25));
        assert!(lru.get(&2).is_none());
    }

    #[test]
    fn lru_priority_evicts_outside_recent_workset_first() {
        let mut lru: Lru<u32, u64> = Lru::new(2, u64::MAX, |v| *v);
        lru.put_detailed_with_priority(1, 10, |_| false);
        lru.put_detailed_with_priority(2, 20, |_| true);
        let result = lru.put_detailed_with_priority(3, 30, |key| *key != 1);

        assert_eq!(result.evicted, vec![(1, 10)]);
        assert!(lru.get(&2).is_some());
        assert!(lru.get(&3).is_some());
    }

    #[test]
    fn recent_workset_membership_expires_after_ttl() {
        let key = ThumbKey { pid: 10, wid: 20 };
        let now = Instant::now();
        let fresh = WorksetSnapshot {
            keys: HashSet::from([key]),
            updated_at: Some(now - WORKSET_SNAPSHOT_MAX_AGE),
        };
        assert_eq!(recent_workset_membership_at(&fresh, key, now), Some(true));

        let expired = WorksetSnapshot {
            keys: HashSet::from([key]),
            updated_at: Some(now - WORKSET_SNAPSHOT_MAX_AGE - Duration::from_millis(1)),
        };
        assert_eq!(recent_workset_membership_at(&expired, key, now), None);
    }

    #[test]
    fn format_workset_uses_pid_and_window_id_pairs() {
        let keys = [ThumbKey { pid: 10, wid: 20 }, ThumbKey { pid: 11, wid: 21 }];
        assert_eq!(format_workset(&keys), "10:20,11:21");
    }

    #[test]
    fn lru_remove_where_drops_matching_entries() {
        let mut lru: Lru<(i32, u32), u64> = Lru::new(10, u64::MAX, |v| *v);
        lru.put((1, 1), 10);
        lru.put((2, 2), 20);
        lru.put((1, 3), 30);
        let removed = lru.remove_where(|(k, _)| k.0 == 1);
        assert_eq!(removed, vec![10, 30]);
        assert!(lru.get(&(2, 2)).is_some());
        assert!(lru.get(&(1, 1)).is_none());
    }

    #[test]
    fn lru_remove_where_can_clear_all_and_reset_cost() {
        let mut lru: Lru<u32, u64> = Lru::new(10, u64::MAX, |v| *v);
        lru.put(1, 10);
        lru.put(2, 20);

        let removed = lru.remove_where(|_| true);
        assert_eq!(removed, vec![10, 20]);
        assert_eq!(lru.len(), 0);
        assert_eq!(lru.total_cost(), 0);
    }

    #[test]
    fn freshness_ttl_boundary() {
        let now = Instant::now();
        // Constructed offsets prove the boundary: just under TTL is fresh, at TTL stale.
        let captured = now - Duration::from_millis(FRESH_TTL_MS as u64 - 1);
        assert!(is_fresh(captured, now, FRESH_TTL_MS));
        let captured = now - Duration::from_millis(FRESH_TTL_MS as u64);
        assert!(!is_fresh(captured, now, FRESH_TTL_MS));
    }

    #[test]
    fn fresh_cache_still_upgrades_when_the_display_needs_more_pixels() {
        let now = Instant::now();
        let captured = now - Duration::from_millis(100);
        assert!(cached_frame_is_usable(captured, 512, 512, now));
        assert!(!cached_frame_is_usable(captured, 512, 640, now));
        // A high-resolution frame remains usable after returning to a lower-demand display.
        assert!(cached_frame_is_usable(captured, 640, 512, now));
    }

    #[test]
    fn summon_refresh_preserves_background_last_known_good_frames() {
        let now = Instant::now();
        let stale = now - Duration::from_millis(FRESH_TTL_MS as u64);
        let fresh = now - Duration::from_millis(100);

        assert_eq!(
            summon_refresh_decision(None, 640, now, false, false),
            SummonRefreshDecision::Missing
        );
        assert_eq!(
            summon_refresh_decision(Some((stale, 512)), 640, now, false, false),
            SummonRefreshDecision::BackgroundLastGood
        );
        assert_eq!(
            summon_refresh_decision(Some((stale, 512)), 640, now, true, false),
            SummonRefreshDecision::FrontmostStale
        );
        assert_eq!(
            summon_refresh_decision(Some((fresh, 640)), 640, now, false, false),
            SummonRefreshDecision::Fresh
        );
    }

    #[test]
    fn summon_refresh_recaptures_the_focused_window_regardless_of_ttl() {
        let now = Instant::now();
        let stale = now - Duration::from_millis(FRESH_TTL_MS as u64);
        let fresh = now - Duration::from_millis(100);

        // The focused window's content changes with user actions at any moment
        // (tab switches / scrolling / playback); even a TTL-"fresh" frame can be
        // outdated content -- recapture unconditionally at every summon.
        assert_eq!(
            summon_refresh_decision(Some((fresh, 640)), 640, now, true, true),
            SummonRefreshDecision::FrontmostStale
        );
        assert_eq!(
            summon_refresh_decision(Some((stale, 512)), 640, now, true, true),
            SummonRefreshDecision::FrontmostStale
        );
        assert_eq!(
            summon_refresh_decision(None, 640, now, true, true),
            SummonRefreshDecision::Missing
        );
        // Same-PID siblings and background windows are unaffected: still Fresh
        // within the TTL, no bulk recapture piggybacking on the focused window.
        assert_eq!(
            summon_refresh_decision(Some((fresh, 640)), 640, now, true, false),
            SummonRefreshDecision::Fresh
        );
        assert_eq!(
            summon_refresh_decision(Some((fresh, 640)), 640, now, false, true),
            SummonRefreshDecision::Fresh
        );
    }

    #[test]
    fn activation_refresh_requires_current_token_and_frontmost_pid() {
        assert!(activation_capture_is_valid(42, true, Some(42)));
        assert!(!activation_capture_is_valid(42, false, Some(42)));
        assert!(!activation_capture_is_valid(42, true, Some(7)));
        assert!(!activation_capture_is_valid(42, true, None));
    }

    #[test]
    fn blank_modal_coverage_detects_suspended_webview_frames() {
        // Suspended-WebView signature: a pixel-uniform white body plus traffic
        // lights inside the skipped title strip -- coverage over content rows is 1.0.
        let (w, h) = (16usize, 16usize);
        let mut rgba = vec![0xFFu8; w * h * 4];
        for (x, rgb) in [(2, (237, 106, 94)), (5, (245, 191, 79)), (8, (99, 197, 84))] {
            let i = x * 4;
            rgba[i] = rgb.0;
            rgba[i + 1] = rgb.1;
            rgba[i + 2] = rgb.2;
        }
        let coverage = blank_modal_coverage(&rgba, w, 2, h).unwrap();
        assert_eq!(coverage, 1.0);
        assert!(coverage >= BLANK_MODAL_COVERAGE_MIN);
    }

    #[test]
    fn blank_modal_coverage_accepts_realistic_ui() {
        // A realistic UI (sidebar + white canvas + text rows) spreads across many
        // buckets; no single bucket approaches the threshold.
        let (w, h) = (16usize, 16usize);
        let mut rgba = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let i = (y * w + x) * 4;
                if x < 5 {
                    rgba[i] = 40;
                    rgba[i + 1] = 40;
                    rgba[i + 2] = 46;
                } else if y % 2 == 0 {
                    rgba[i] = 255;
                    rgba[i + 1] = 255;
                    rgba[i + 2] = 255;
                } else {
                    rgba[i] = 200;
                    rgba[i + 1] = 210;
                    rgba[i + 2] = 220;
                }
                rgba[i + 3] = 255;
            }
        }
        let coverage = blank_modal_coverage(&rgba, w, 2, h).unwrap();
        assert!(coverage < BLANK_MODAL_COVERAGE_MIN);
    }

    #[test]
    fn blank_modal_coverage_flags_uniform_dark_content() {
        // A dark-theme suspended frame is blank too: the body is a pixel-uniform
        // dark color with bucket coverage 1.0.
        let (w, h) = (8usize, 8usize);
        let mut rgba = Vec::with_capacity(w * h * 4);
        for _ in 0..w * h {
            rgba.extend_from_slice(&[10, 10, 12, 255]);
        }
        assert!(blank_modal_coverage(&rgba, w, 1, h).unwrap() >= BLANK_MODAL_COVERAGE_MIN);
    }

    #[test]
    fn blank_modal_coverage_quantizes_mild_noise_and_rejects_empty_region() {
        // 5-bit quantization buckets 250 with 255: mild compression noise cannot
        // hide a blank frame.
        let (w, h) = (8usize, 8usize);
        let mut rgba = vec![255u8; w * h * 4];
        for y in 1..h {
            rgba[(y * w + 1) * 4] = 250;
        }
        assert!(blank_modal_coverage(&rgba, w, 1, h).unwrap() >= BLANK_MODAL_COVERAGE_MIN);
        // No content rows to measure -> None.
        assert!(blank_modal_coverage(&rgba, w, h, h).is_none());
        assert!(blank_modal_coverage(&[], 0, 0, 0).is_none());
    }

    #[test]
    fn the_blank_verdict_separates_content_from_no_verdict() {
        // The three outcomes a measurement needs. "Could not look" must not be reported as
        // "there is content": the production entry point deliberately collapses both to
        // `Some(false)`, which is why a measurement reads the verdict instead.
        let (w, h) = (8usize, 8usize);
        let blank = vec![255u8; w * h * 4];
        assert_eq!(
            blank_verdict_from_sample(Some(&blank), w, 1, h),
            BlankVerdict::Blank
        );

        let mut content = vec![255u8; w * h * 4];
        for y in 1..h {
            for x in 0..w {
                content[(y * w + x) * 4] = (x * 31) as u8;
            }
        }
        assert_eq!(
            blank_verdict_from_sample(Some(&content), w, 1, h),
            BlankVerdict::Content
        );

        // No sample at all (the pixel read failed), and a sample too short for the requested
        // region: both are "no verdict".
        assert_eq!(
            blank_verdict_from_sample(None, w, 1, h),
            BlankVerdict::Undecidable
        );
        assert_eq!(
            blank_verdict_from_sample(Some(&blank[..16]), w, 1, h),
            BlankVerdict::Undecidable
        );
        assert_eq!(
            blank_verdict_from_sample(Some(&blank), w, h, h),
            BlankVerdict::Undecidable
        );
    }

    #[test]
    fn blank_frame_action_matrix() {
        use BlankFrameAction::*;
        // Background + empty cache: the first frame is stored as a placeholder
        // seed (replacing the old icon fallback).
        assert_eq!(
            blank_frame_action(false, false, false, false, false),
            StoreSeed
        );
        assert_eq!(
            blank_frame_action(false, true, false, false, false),
            StoreSeed
        );
        // Background + cached frame: blanks are always dropped to keep the
        // last-known-good image (one-way upgrade).
        assert_eq!(
            blank_frame_action(false, false, true, false, false),
            DiscardKeepLastGood
        );
        assert_eq!(
            blank_frame_action(false, true, true, true, false),
            DiscardKeepLastGood
        );
        // A blank frontmost frame is what the user sees; store it (also when an
        // activation refresh has no good frame to protect).
        assert_eq!(blank_frame_action(true, false, false, false, false), Store);
        assert_eq!(blank_frame_action(true, true, false, true, false), Store);
        // A blank frontmost activation refresh with an existing frame: drop it and
        // schedule one delayed retry.
        assert_eq!(
            blank_frame_action(true, true, true, true, false),
            DiscardRetryActivation
        );
        // Retry slot already taken: stop retrying and store the truth.
        assert_eq!(blank_frame_action(true, true, true, false, false), Store);
        // Appearance-transition recaptures: blank overwrites the background
        // protection.
        assert_eq!(
            blank_frame_action(false, false, true, false, true),
            StoreAppearanceRefresh
        );
        assert_eq!(
            blank_frame_action(false, false, false, false, true),
            StoreAppearanceRefresh
        );
        // The activation retry still outranks the appearance overwrite (a theme
        // job merged with an activation request): take the 1.4s backstop first --
        // the retried real frame satisfies appearance consistency too.
        assert_eq!(
            blank_frame_action(true, true, true, true, true),
            DiscardRetryActivation
        );
        // An activation job with the appearance flag but no retry slot left:
        // store as truth (appearance semantics).
        assert_eq!(
            blank_frame_action(true, true, true, false, true),
            StoreAppearanceRefresh
        );
    }

    #[test]
    fn capture_state_propagates_appearance_refresh_flag() {
        let mut state = CaptureState::default();
        let key = ThumbKey { pid: 10, wid: 20 };
        let gen = state.pid_generation(key.pid);

        // A standalone appearance request: the flag rides out with the job.
        assert!(state.request_for_generation(key, 512, CapturePriority::Visible, gen, true, None));
        let job = state.take_next().unwrap();
        assert!(job.appearance_refresh);
        assert!(!state.finish(job));

        // Ordinary jobs carry no flag by default.
        assert!(state.request(key, 512, CapturePriority::Startup));
        let job = state.take_next().unwrap();
        assert!(!job.appearance_refresh);
        assert!(!state.finish(job));

        // An appearance request merging into a pending ordinary job lights the
        // flag up (OR semantics).
        assert!(state.request(key, 512, CapturePriority::Startup));
        assert!(!state.request_for_generation(key, 512, CapturePriority::Visible, gen, true, None));
        let job = state.take_next().unwrap();
        assert!(job.appearance_refresh);
        assert_eq!(job.priority, CapturePriority::Visible);
        assert!(!state.finish(job));

        // The activation path never carries the appearance flag.
        assert_eq!(
            state.request_activation(key, 512, Instant::now(), gen),
            ActivationRequestResult::Enqueued
        );
        let job = state.take_next().unwrap();
        assert!(!job.appearance_refresh);
    }

    #[test]
    fn capture_state_requeues_when_appearance_refresh_merges_into_running_job() {
        let mut state = CaptureState::default();
        let key = ThumbKey { pid: 10, wid: 20 };
        let gen = state.pid_generation(key.pid);

        // An ordinary job of the SAME priority is already running when the theme
        // refresh merges in -- none of the three regular fields change.
        assert!(state.request(key, 512, CapturePriority::Visible));
        let running = state.take_next().unwrap();
        assert!(!running.appearance_refresh);
        assert!(!state.request_for_generation(key, 512, CapturePriority::Visible, gen, true, None));

        // Finishing the old job must keep the pending entry for the appearance
        // recapture instead of silently dropping it.
        assert!(state.finish(running));
        let follow_up = state.take_next().unwrap();
        assert!(follow_up.appearance_refresh);

        // The follow-up carries the flag itself, so finishing it does not loop.
        assert!(!state.finish(follow_up));
        assert!(state.take_next().is_none());
    }

    #[test]
    fn capture_state_ignores_duplicate_activation_scheduling_for_the_same_token() {
        let mut state = CaptureState::default();
        let key = ThumbKey { pid: 10, wid: 20 };
        let gen = state.pid_generation(key.pid);
        let activated_at = Instant::now();

        assert_eq!(
            state.request_activation(key, 512, activated_at, gen),
            ActivationRequestResult::Enqueued
        );
        let running = state.take_next().unwrap();
        assert_eq!(running.activation_at, Some(activated_at));

        // A second scheduling of the SAME token (the 808 + backstop dual paths)
        // merges into the running job without advancing freshness; finishing it
        // must not append a redundant follow-up capture.
        assert_eq!(
            state.request_activation(key, 512, activated_at, gen),
            ActivationRequestResult::Merged { running: true }
        );
        assert!(!state.finish(running));
        assert!(state.take_next().is_none());

        // A genuinely new activation (different token) still advances freshness.
        let later = activated_at + Duration::from_millis(1);
        assert_eq!(
            state.request_activation(key, 512, later, gen),
            ActivationRequestResult::Enqueued
        );
        let job = state.take_next().unwrap();
        assert_eq!(job.activation_at, Some(later));
        assert!(!state.finish(job));
        assert!(state.take_next().is_none());
    }

    #[test]
    fn activation_request_reports_merge_and_rejection_separately() {
        let mut state = CaptureState::default();
        let key = ThumbKey { pid: 10, wid: 20 };
        let gen = state.pid_generation(key.pid);
        let activated_at = Instant::now();

        assert_eq!(
            state.request_activation(key, 512, activated_at, gen),
            ActivationRequestResult::Enqueued
        );
        assert_eq!(
            state.request_activation(key, 512, activated_at, gen),
            ActivationRequestResult::Merged { running: false }
        );

        let running = state.take_next().unwrap();
        assert_eq!(
            state.request_activation(key, 512, activated_at, gen),
            ActivationRequestResult::Merged { running: true }
        );
        assert!(!state.finish(running));

        state.cancel_pid(key.pid);
        assert_eq!(
            state.request_activation(key, 512, activated_at, 1),
            ActivationRequestResult::Rejected
        );
    }

    #[test]
    fn blank_retry_marker_is_cleared_only_for_its_captured_job() {
        let mut state = CaptureState::default();
        let key = ThumbKey { pid: 10, wid: 20 };
        let gen = state.pid_generation(key.pid);
        assert_eq!(
            state.request_activation(key, 512, Instant::now(), gen),
            ActivationRequestResult::Enqueued
        );
        state.desired.get_mut(&key).unwrap().blank_retry = true;
        let job = state.take_next().unwrap();
        assert!(state.clear_blank_retry_marker(job));
        assert!(!state.desired.get(&key).unwrap().blank_retry);

        let stale = CaptureJob {
            token: job.token.wrapping_add(1),
            ..job
        };
        state.desired.get_mut(&key).unwrap().blank_retry = true;
        assert!(!state.clear_blank_retry_marker(stale));
        assert!(state.desired.get(&key).unwrap().blank_retry);
    }

    /// The ledger's bound, stated as a set inclusion so it can FAIL: the ledger's own size is not on
    /// the right-hand side. A build that never reclaims must violate it.
    ///
    /// Every growth entry point reports growth, including the first generation query -- otherwise a
    /// pid whose row was created by a query (before its launch notification) would never trigger a
    /// reclaim for its whole lifecycle.
    #[test]
    fn the_first_generation_query_reports_growth() {
        let mut state = CaptureState::default();
        let (first, grew) = state.pid_generation_reporting_growth(9);
        assert!(grew, "creating the row is growth");
        let (again, grew_again) = state.pid_generation_reporting_growth(9);
        assert!(!grew_again, "a repeat query must not scan");
        assert_eq!(first, again);
        // And the two older entry points still report their own growth.
        assert!(state.cancel_pid(1000), "a new pid is growth");
        assert!(!state.cancel_pid(1000), "an existing row is not");
        assert!(state.activate_pid(1001));
        assert!(!state.activate_pid(1001));
    }

    /// The trigger CHAIN, not just the helper: a first generation query through the public entry
    /// point must leave the ledger asking for a reclaim, and consuming it must clear the request.
    ///
    /// An earlier version asserted only that `pid_generation_reporting_growth` returned `true`, which
    /// is why a caller that dropped the flag went unnoticed.
    #[test]
    fn a_first_generation_query_leaves_a_reclaim_pending() {
        let mut state = CaptureState::default();
        assert!(
            !state.growth_pending(),
            "a new ledger has nothing to reclaim"
        );
        let _ = state.pid_generation(31);
        assert!(
            state.growth_pending(),
            "minting a row through `pid_generation` must leave a reclaim pending"
        );
        // Repeating the query is the hot path: it must not ask for a scan.
        let observed = state.generations_snapshot();
        // Reclaim with the pid still live, so the row survives and the repeat sees it.
        let live: std::collections::HashSet<i32> = [31].into_iter().collect();
        state.reclaim(&observed, &live);
        assert!(!state.growth_pending(), "the reclaim consumes the request");
        let _ = state.pid_generation(31);
        assert!(
            !state.growth_pending(),
            "a repeat query must not request a scan"
        );
    }

    /// A row created WHILE the reclaim query ran was never observed, so the request it left
    /// behind must survive the reclaim -- otherwise that growth never gets its own reclaim.
    #[test]
    fn a_reclaim_keeps_a_request_for_rows_it_did_not_observe() {
        let mut state = CaptureState::default();
        let _ = state.pid_generation(1);
        let observed = state.generations_snapshot();
        // A second pid appears after the query started.
        let _ = state.pid_generation(2);
        let live: std::collections::HashSet<i32> = [1].into_iter().collect();
        state.reclaim(&observed, &live);
        assert!(
            state.has_row(2),
            "a row the query never saw must not be reclaimed"
        );
        assert!(
            state.growth_pending(),
            "the unobserved growth must still be asking for a reclaim"
        );
    }

    /// Every production site that mints a row must be paired with a reclaim notice, so no growth
    /// can be left without one. The scan reads the source, because the pairing lives at call sites
    /// rather than in a type.
    #[test]
    fn every_row_minting_site_publishes_a_reclaim_notice() {
        let root = concat!(env!("CARGO_MANIFEST_DIR"), "/src/thumbnail");
        let mut missing = Vec::new();
        let mut checked = 0;
        for file in ["capture.rs", "pregen.rs"] {
            let path = format!("{root}/{file}");
            let Ok(source) = std::fs::read_to_string(&path) else {
                continue;
            };
            let production = source.split("#[cfg(test)]").next().unwrap_or(&source);
            let lines: Vec<&str> = production.lines().collect();
            for (index, line) in lines.iter().enumerate() {
                if !line.contains(".pid_generation(") || line.trim_start().starts_with("//") {
                    continue;
                }
                checked += 1;
                let window = lines[index..(index + 6).min(lines.len())].join("\n");
                if !window.contains("reclaim_if_growth_pending") {
                    missing.push(format!("{file}:{}", index + 1));
                }
            }
        }
        assert!(checked > 1, "the scan found only {checked} call sites");
        assert!(
            missing.is_empty(),
            "a row-minting site with no reclaim notice: {missing:?}"
        );
    }
    #[test]
    fn the_ledger_stays_inside_its_bound_after_each_reclaim() {
        let mut state = CaptureState::default();
        // Thousands of launch/terminate cycles over distinct pids, reclaiming as production does.
        for pid in 1..=2000i32 {
            state.cancel_pid(pid);
            // The query observes what exists now; nothing is live and nothing is referenced.
            let observed = state.generations_snapshot();
            state.reclaim(&observed, &std::collections::HashSet::new());
        }
        assert!(
            state.ledger_pids().is_empty(),
            "every terminated pid with no live answer and no reference must be reclaimed"
        );
        // The bound holds immediately after a reclaim, for a mixed set.
        let mut state = CaptureState::default();
        state.activate_pid(7);
        state.cancel_pid(8);
        let live: std::collections::HashSet<i32> = [7].into_iter().collect();
        state.reclaim(&state.generations_snapshot(), &live);
        assert_eq!(state.ledger_pids(), [7].into_iter().collect());
    }

    /// A reclaimed pid's next generation is greater than any it had, so an old job cannot be
    /// re-admitted when the row comes back.
    #[test]
    fn a_reclaimed_pid_never_re_admits_an_old_job() {
        let mut state = CaptureState::default();
        let key = ThumbKey { pid: 42, wid: 1 };
        let old_generation = state.pid_generation(42);
        state.cancel_pid(42);
        // Reclaim the row entirely, then the pid comes back as a new incarnation.
        let observed = state.generations_snapshot();
        state.reclaim(&observed, &std::collections::HashSet::new());
        assert!(state.ledger_pids().is_empty(), "the row is gone");
        state.activate_pid(42);
        let new_generation = state.pid_generation(42);
        assert!(
            new_generation > old_generation,
            "a reclaimed pid must get a higher generation, not restart at 0"
        );
        assert!(
            !state.request_for_generation(
                key,
                100,
                CapturePriority::Visible,
                old_generation,
                false,
                None
            ),
            "an old job for the previous incarnation must still be refused"
        );
        assert!(
            state.request_for_generation(
                key,
                100,
                CapturePriority::Visible,
                new_generation,
                false,
                None
            ),
            "the new incarnation is capturable"
        );
    }

    /// The regression the reviewer found: a job that captured generation 0 before any row existed
    /// stayed legal after a terminated row was reclaimed, because "no row" was read as "generation 0
    /// is current". Minting the row on first use is what closes it.
    #[test]
    fn a_job_from_before_the_first_row_is_refused_after_reclaim() {
        let mut state = CaptureState::default();
        let key = ThumbKey { pid: 77, wid: 1 };
        // The real entry point: a job takes its generation from the ledger, which mints the row.
        let generation = state.pid_generation(77);
        // The app terminates during the debounce, then the row is reclaimed.
        state.cancel_pid(77);
        let observed = state.generations_snapshot();
        state.reclaim(&observed, &std::collections::HashSet::new());
        assert!(state.ledger_pids().is_empty(), "the row is gone");
        // The old job must still be refused: a missing row approves nothing.
        assert!(
            !state.request_for_generation(
                key,
                100,
                CapturePriority::Visible,
                generation,
                false,
                None
            ),
            "an old job must not be re-admitted once its row has been reclaimed"
        );
    }

    /// The stale-answer guard: a row created or bumped WHILE the query ran was never observed, so an
    /// old "not live" answer must not delete it.
    #[test]
    fn a_query_answer_does_not_touch_rows_it_did_not_observe() {
        let mut state = CaptureState::default();
        state.cancel_pid(5);
        // The query starts here and sees pid 5 at this generation...
        let observed = state.generations_snapshot();
        // ...but before the answer is applied, a new incarnation appears.
        state.activate_pid(5);
        let new_generation = state.pid_generation(5);
        // Applying the old answer must leave the new row alone.
        state.reclaim(&observed, &std::collections::HashSet::new());
        assert!(
            state.ledger_pids().contains(&5),
            "a row whose generation moved after the query must not be reclaimed on the old answer"
        );
        assert_eq!(state.pid_generation(5), new_generation);
        // Counter-example: with a fresh observation of the same state, the row IS reclaimed.
        let observed = state.generations_snapshot();
        state.reclaim(&observed, &std::collections::HashSet::new());
        assert!(state.ledger_pids().is_empty());
    }

    #[test]
    fn target_height_tracks_card_size_and_live_screen_scale() {
        // A base card on 2x fits 512px; a ~271pt 1.5x card upgrades to 640px on a
        // 2x 4K/5K display. A 1x external display needs no upgrade; future 3x uses 1024px.
        assert_eq!(target_px_height(177.5, 2.0), 512);
        assert_eq!(target_px_height(271.25, 2.0), 640);
        assert_eq!(target_px_height(271.25, 1.0), 512);
        assert_eq!(target_px_height(271.25, 3.0), 1024);
        assert_eq!(target_px_height(f64::NAN, 2.0), 512);
    }

    #[test]
    fn fit_size_fits_long_edge_and_letterboxes_short_edge() {
        // 16:9 content into a 4:3 box: the content is wider, so the width fits the
        // box and the height shrinks proportionally (letterboxed top/bottom).
        let (w, h) = fit_size(160.0, 90.0, 400.0, 300.0);
        assert_eq!(w, 400.0);
        assert!((h - 225.0).abs() < 1e-9);
        // Portrait content into a landscape box: the content is narrower, so the
        // height fits the box and the width shrinks (letterboxed left/right).
        let (w, h) = fit_size(90.0, 160.0, 400.0, 300.0);
        assert_eq!(h, 300.0);
        assert!((w - 168.75).abs() < 1e-9);
        // Same aspect ratio: an exact fill.
        let (w, h) = fit_size(200.0, 100.0, 400.0, 200.0);
        assert_eq!((w, h), (400.0, 200.0));
        // Degenerate inputs fall back to the box size (no negatives / NaN).
        assert_eq!(fit_size(0.0, 90.0, 400.0, 300.0), (400.0, 300.0));
        // Core invariant: the fit result must fit ENTIRELY inside the box.
        let (w, h) = fit_size(1920.0, 1080.0, 184.0, 115.0);
        assert!(w <= 184.0 && h <= 115.0);
    }

    #[test]
    fn fit_target_shrinks_proportionally_and_never_upscales() {
        // Large images shrink proportionally by height.
        assert_eq!(fit_target(1920, 1080, 512), (910, 512));
        // Below-cap images stay untouched (no upscale).
        assert_eq!(fit_target(800, 450, 512), (800, 450));
        // Extreme ratios keep a floor of 1px width.
        assert_eq!(fit_target(10, 5000, 512), (1, 512));
        // Degenerate inputs pass through.
        assert_eq!(fit_target(0, 0, 512), (0, 0));
    }
}

// SMOKE_CELL=M2 -- read by scripts/smoke-runners.sh, which refuses a runner
// without exactly one declaration. Really captures a Finder window through CGS, with Screen Recording.
// SMOKE_DISTURBS=focus,screen
#[test]
#[ignore]
fn cgshwc_capture_smoke() {
    // Really capture a Finder window: verifies dlsym symbol resolution, the CGS
    // call chain, and downscaling. Needs a GUI session + Screen Recording; CI
    // skips automatically without the permission.
    if !capture_allowed() {
        crate::smoke_verdict::report(
            "cgshwc_capture_smoke",
            crate::smoke_verdict::Verdict::NotRun("Screen Recording not granted".into()),
        );
        return;
    }
    let pid: i32 = unsafe {
        let key = crate::ffi::make_nsstring("com.apple.finder");
        let apps: *mut AnyObject = msg_send![
            class!(NSRunningApplication),
            runningApplicationsWithBundleIdentifier: key
        ];
        CFRelease(key as *const c_void);
        let count: usize = msg_send![apps, count];
        if count == 0 {
            eprintln!("[smoke] Finder not running; skipping");
            return;
        }
        let app: *mut AnyObject = msg_send![apps, objectAtIndex: 0usize];
        msg_send![app, processIdentifier]
    };
    let windows = crate::window_collector::get_ax_windows_for_pid(pid).expect("Finder AX windows");
    let wid = windows
        .iter()
        .find(|(_, _, minimized)| !*minimized)
        .map(|(wid, _, _)| *wid)
        .expect("Finder has no visible window");
    let scale: f64 = unsafe {
        let screen: *mut AnyObject = msg_send![class!(NSScreen), mainScreen];
        if screen.is_null() {
            2.0
        } else {
            msg_send![screen, backingScaleFactor]
        }
    };
    // Drive the real capture with a maximally enlarged card preview; the current 2x Retina
    // environment takes the 640px path, covering bestResolution plus dynamic downscaling.
    let target_px_h = target_px_height(271.25, scale);
    let bounds = crate::window_collector::window_public_bounds(wid);
    let t = unsafe { capture_window(wid, target_px_h, bounds) }
        .expect("CGSHWCCaptureWindowList failed")
        .thumb;
    assert!(t.w_px > 0 && t.h_px > 0, "degenerate capture size");
    assert_eq!(t.captured_for_px_h, target_px_h);
    println!(
        "[smoke] captured Finder window {wid}: {}x{} target={}",
        t.w_px, t.h_px, target_px_h
    );
    // Also verify the render-side CGImage -> NSImage conversion (regression site
    // of the msg_send encoding trap).
    let ns = unsafe {
        crate::overlay::nsimage_from_cgimage(
            t.img,
            objc2_foundation::NSSize::new(t.w_px as f64 / scale, t.h_px as f64 / scale),
        )
    };
    assert!(!ns.is_null(), "nsimage_from_cgimage returned null");
    unsafe { CFRelease(t.img) };
    crate::smoke_verdict::report(
        "cgshwc_capture_smoke",
        crate::smoke_verdict::Verdict::Passed { checks: 1 },
    );
}

/// The full-window capture path for a window that hangs past the display edge.
// SMOKE_CELL=M2 -- read by scripts/smoke-runners.sh, which refuses a runner
// without exactly one declaration. Creates and shows a marked test window, then captures it.
// SMOKE_DISTURBS=focus,screen
#[test]
#[ignore]
fn offscreen_capture_smoke() {
    // The window is AppKit main-thread work and the capture needs Screen Recording, so the
    // assertions run in an app child; the child records its own verdict and this runner forwards it.
    crate::smoke_verdict::run_smoke_child(
        "offscreen_capture_smoke",
        &["--smoke-offscreen-capture"],
    );
}
