//! Window-snapshot refresh pipeline: request merging (summon wins), the background
//! collector thread, generation guarding, main-thread application (MRU merge,
//! selection anchoring, single-shot first frame), and WindowServer event consumption.
//! Split out of main.rs; AppState/TAB_STATE/CONTROLLER remain owned by main.rs and
//! are accessed here through crate:: paths.

use objc2::runtime::{AnyObject, Sel};
use objc2::{msg_send, sel};
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Overlay presentation hooks: window_refresh decides only WHEN the card surface must
/// re-render, never WHO renders it (it used to call overlay::* directly, forming a module
/// cycle against the overlay -> window_refresh request direction). main() injects the
/// overlay implementations at startup, making the dependency one-way.
pub(crate) struct OverlayPresenter {
    /// Whether a card-close reflow transition is running (snapshots defer while it does).
    pub(crate) card_close_in_progress: fn() -> bool,
    /// First snapshot ready with Cmd already released: commit the pick without ever showing.
    pub(crate) commit_first_summon: fn(backward: bool),
    /// First snapshot ready: show the overlay once (single-shot render).
    pub(crate) show_first_summon: fn(backward: bool),
    /// Take the pending display-relayout flag (re-layout to the new screen geometry).
    pub(crate) take_display_relayout_pending: fn() -> bool,
    /// Reset the thumbnail visible range/scroll/navigation anchor (before a full rebuild).
    pub(crate) reset_thumbnail_state: fn(),
    pub(crate) show_overlay: fn(),
    pub(crate) refresh_highlight: fn(),
    /// Rebuild only the cards whose presented flags changed, preserving frames, overlay position
    /// and scroll. Used when the window set and order are unchanged.
    pub(crate) rebuild_cards: fn(&[usize]),
}

static OVERLAY_PRESENTER: OnceLock<OverlayPresenter> = OnceLock::new();

/// Register the overlay presentation implementations at startup; when unregistered (unit
/// tests/smoke runs) query hooks return neutral values and action hooks no-op.
pub(crate) fn register_overlay_presenter(presenter: OverlayPresenter) {
    let _ = OVERLAY_PRESENTER.set(presenter);
}

fn overlay_presenter() -> Option<&'static OverlayPresenter> {
    OVERLAY_PRESENTER.get()
}
use std::thread;

use crate::ffi::frontmost_app_info;
use crate::performance;
use crate::thumbnail;
use crate::window_collector::{
    bump_window_mru, collect_windows_for_pid, collect_windows_with_frontmost_bump,
    forget_ax_identified_window, forget_non_normal_window, owner_pid_for_cgwid,
    sort_windows_by_mru, CollectionPass, MruMap, WindowInfo,
};
use crate::window_server;
use crate::{log_debug, with_tab_state, AppState, CONTROLLER, WINDOW_COUNT};

#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WindowRefreshReason {
    Lifecycle = 1,
    Summon = 2,
}

impl WindowRefreshReason {
    fn bumps_frontmost(self) -> bool {
        matches!(self, Self::Summon)
    }

    fn merge(self, other: Self) -> Self {
        if self.bumps_frontmost() || other.bumps_frontmost() {
            Self::Summon
        } else {
            Self::Lifecycle
        }
    }

    fn from_raw(value: u8) -> Option<Self> {
        match value {
            value if value == Self::Lifecycle as u8 => Some(Self::Lifecycle),
            value if value == Self::Summon as u8 => Some(Self::Summon),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WindowRefreshRequest {
    Full(WindowRefreshReason),
    Focused { pid: i32, window_id: u32 },
}

struct WindowRefreshResult {
    generation: u64,
    /// When this request started, before the MRU map was cloned. A state entry newer than this was
    /// bumped after the pass looked, so a prune must not drop it (see `merge_refreshed_mru`).
    started_at: Instant,
    space_transition_generation: u64,
    /// The scope-observation pass this result's windows were collected in. The guard publishes on
    /// acceptance and discards on every other path, so a superseded or prewarm collection can never
    /// publish its observations.
    scope_pass: Option<crate::thumbnail::ScopePass>,
    /// The AX pid evidence (`published`, `recovered`) the pass that produced `windows` observed.
    ax_pid_evidence: Option<(Vec<i32>, Vec<i32>, Vec<i32>)>,
    windows: Vec<WindowInfo>,
    mru: MruMap,
    replace_pid: Option<i32>,
    active_key: Option<(i32, u32)>,
    // Exact frontmost window resolved during a first-summon refresh.  This must be carried
    // alongside the snapshot so the first frame does not reuse a stale same-PID focus_key.
    summon_focus_key: Option<(i32, u32)>,
    /// The WindowServer-observation set, taken from the collection pass's own CG snapshot.
    ///
    /// `None` means the pass produced no snapshot; the apply stage then keeps the current
    /// subscriptions instead of clearing them. Carrying this is what removed a full
    /// `CGWindowListCopyWindowInfo` from the main thread on every apply.
    subscriptions: Option<Vec<(u32, i32)>>,
    /// Whether the pass's PRIMARY candidate enumeration completed. A full pass with a failed
    /// enumeration answers with an empty window list, which is not the same answer as "this policy
    /// admits no windows" (see `CollectionPass::candidates_complete`).
    candidates_complete: bool,
    /// The per-window refusal reasons this pass recorded, taken on the collection thread and
    /// published only if the main thread accepts the result.
    rejections: Vec<(i32, u32, crate::e2e_state::CardRejection)>,
}

static WINDOW_REFRESH_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
// Keep the highest-priority pending reason so a summon refresh cannot be downgraded to a lifecycle refresh.
static WINDOW_REFRESH_PENDING: AtomicU8 = AtomicU8::new(0);
static WINDOW_REFRESH_PENDING_FOCUS: LazyLock<Mutex<Option<(i32, u32)>>> =
    LazyLock::new(|| Mutex::new(None));
static WINDOW_REFRESH_GENERATION: AtomicU64 = AtomicU64::new(0);
/// Set when a candidate-policy change (the "other desktops" switch, the exclusion list) discarded
/// the committed candidates and asked for a full pass under the new policy. While it stands, a
/// directed result may update observation data but must not write the candidate list, and only a
/// full pass whose primary enumeration completed clears it.
static CANDIDATES_INVALID: AtomicBool = AtomicBool::new(false);
/// How many consecutive failed primary enumerations were retried since the invalidation. Bounded, so
/// a persistently failing enumeration cannot spin the collection thread forever.
static POLICY_FULL_RETRIES: AtomicU32 = AtomicU32::new(0);
const POLICY_FULL_RETRY_LIMIT: u32 = 3;
static WINDOW_REFRESH_RESULT: LazyLock<Mutex<Option<WindowRefreshResult>>> =
    LazyLock::new(|| Mutex::new(None));

/// Merge one refresh's MRU result into the live map so a prune actually lands.
///
/// The worker prunes entries whose window no longer exists, but the main thread must neither
/// replace `state.mru` with the result (a bump after the request started would be lost) nor start
/// from `state.mru` and only insert (which is what kept every pruned entry alive forever). A state
/// entry survives when the result still has the key (live, or refreshed by this pass) or when it was
/// bumped after this pass started looking; otherwise the pass's prune decided the window is gone.
fn merge_refreshed_mru(
    state: &MruMap,
    refreshed: MruMap,
    started_at: Instant,
    prune: bool,
) -> MruMap {
    if !prune {
        // A directed pass looked at one app's windows only, so a key missing from its map is not
        // evidence that the window is gone. Merge newer timestamps and leave everything else alone.
        let mut merged = state.clone();
        for (key, timestamp) in refreshed {
            if merged.get(&key).is_none_or(|current| *current < timestamp) {
                merged.insert(key, timestamp);
            }
        }
        return merged;
    }
    let mut merged = refreshed;
    for (key, timestamp) in state {
        if !merged.contains_key(key) && *timestamp <= started_at {
            continue;
        }
        if merged.get(key).is_none_or(|current| *current < *timestamp) {
            merged.insert(*key, *timestamp);
        }
    }
    merged
}
static LIFECYCLE_BACKSTOP_STARTED: OnceLock<()> = OnceLock::new();
static DEFERRED_REFRESH_HANDOFF_TOKEN: AtomicU64 = AtomicU64::new(0);
static DEFERRED_REFRESH_HANDOFF_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));
const DEFERRED_REFRESH_WATCHDOG_TIMEOUT: Duration = Duration::from_secs(1);

/// Hand-off watchdog for the in-flight flag: the flag is set by the request path and the
/// release duty is passed along in stages (requester -> worker -> main-thread apply -> the
/// deferred re-entry apply schedules during a card-close transition) via hand_off(); if any
/// stage panics or returns early before passing it on, Drop resets the flag at once. A panic
/// therefore costs one refresh instead of parking WINDOW_REFRESH_IN_FLIGHT at true and silently
/// disabling the whole refresh pipeline -- which is what produced the ghost card.
///
/// The panic vectors are not limited to one, and the guard treats them alike: the one measured
/// in practice was the debug main-thread assertion raised when the backstop entered the request
/// path from its own thread; a poisoned `lock().unwrap()` in the worker stage or a panic inside
/// plain Rust (collection, sorting) belongs to the same class.
struct InFlightGuard {
    armed: bool,
}

impl InFlightGuard {
    fn new() -> Self {
        Self { armed: true }
    }

    /// Give up this release: the duty moves to a later stage (the main-thread apply after the
    /// worker posts, or the re-entry apply schedules during a card-close transition). The flag
    /// stays set; if that stage panics in turn, its own guard covers it.
    fn hand_off(mut self) {
        self.armed = false;
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if self.armed {
            WINDOW_REFRESH_IN_FLIGHT.store(false, Ordering::Release);
        }
    }
}

/// Request one bounded background window snapshot; only one task may run at a time,
/// preventing rapid shortcut presses from creating a thread storm.
pub(crate) fn request_window_refresh() {
    request_window_refresh_for(WindowRefreshReason::Summon);
}

/// A candidate-policy change (the "other desktops" switch, the exclusion list): the committed
/// candidates no longer describe what the policy admits, and a collection already running under the
/// old policy must not be applied or reused.
///
/// The order is part of the contract:
/// 1. bump the generation, so every result already in flight -- full OR directed -- is stale;
/// 2. discard the committed candidates and mark the pipeline as having no valid snapshot for the
///    current policy, so nothing can show, navigate to or commit an old or partial card set (the
///    first-frame deadline then shows the empty state instead);
/// 3. go through the FORMAL request entry, so the full pass starts immediately when the pipeline is
///    idle.
///
/// The queued result is deliberately NOT taken here: a main-thread callback may already be posted
/// for it, and that callback owns the release of `WINDOW_REFRESH_IN_FLIGHT`. Taking the result would
/// leave the callback with nothing to consume and the in-flight flag armed with no owner -- the
/// refresh pipeline would stay wedged and later summons, focus events and backstops could only
/// queue. The bumped generation above is what makes the callback reject that result, release the
/// flag and start the pass this function asked for.
///
/// The caller dismisses the overlay (`overlay::reset_switcher`) on this same main-thread turn.
pub(crate) fn invalidate_collection_for_policy_change() {
    mark_policy_invalidated();
    with_tab_state(|state_opt| {
        if let Some(state) = state_opt.as_mut() {
            state.windows.clear();
            state.selected = 0;
            state.summon_keys = None;
            state.user_picked = false;
            state.selected_target_key = None;
            WINDOW_COUNT.store(0, Ordering::Release);
        }
    });
    request_window_refresh_request(WindowRefreshRequest::Full(WindowRefreshReason::Lifecycle));
}

/// The statics half of a candidate-policy invalidation: newest generation, the mark, and a reset retry
/// budget. Split out so the one invariant that caused a wedged pipeline is asserted headlessly: the
/// queued result is NOT taken here (a posted main-thread callback owns its release).
fn mark_policy_invalidated() {
    WINDOW_REFRESH_GENERATION.fetch_add(1, Ordering::AcqRel);
    CANDIDATES_INVALID.store(true, Ordering::Release);
    POLICY_FULL_RETRIES.store(0, Ordering::Release);
}

/// Periodically reconcile the window/thumbnail set when private WindowServer lifecycle
/// notifications are unavailable or an event is dropped.
pub(crate) fn start_lifecycle_backstop() {
    if LIFECYCLE_BACKSTOP_STARTED.set(()).is_err() {
        return;
    }
    thread::Builder::new()
        .name("window-lifecycle-backstop".into())
        .spawn(|| loop {
            thread::sleep(Duration::from_secs(5));
            let controller = CONTROLLER.lock().unwrap().map(|ptr| ptr.0);
            if let Some(controller) = controller {
                unsafe {
                    let _: () = msg_send![controller,
                        performSelectorOnMainThread: sel!(handleLifecycleBackstop:),
                        withObject: std::ptr::null::<AnyObject>(),
                        waitUntilDone: false
                    ];
                }
            }
        })
        .expect("spawn window-lifecycle-backstop thread");
}

pub(crate) extern "C" fn on_lifecycle_backstop(_self: *mut c_void, _cmd: Sel, _arg: *mut c_void) {
    crate::callback_guard::void("on_lifecycle_backstop", || {
        let recalibrated = crate::window_collector::hidden_apps::refresh_if_stale_on_main();
        if recalibrated {
            // A recalibration can change the hidden state; the replacement pass must supersede an
            // in-flight result that carries the old snapshot.
            request_visibility_refresh();
        } else {
            request_lifecycle_window_refresh();
        }
    });
}

/// Record an explicit Workspace notification or a fullscreen-scoped onscreen-window flip.
/// Requests merge through the ordinary queue, then one post-settle refresh publishes a clean set.
pub(crate) fn note_space_transition(explicit_notification: bool) {
    let transition_at = Instant::now();
    if explicit_notification {
        crate::space_transition::note_explicit_transition(transition_at);
    }
    let snapshot = crate::space_transition::record_transition_at(transition_at);
    crate::e2e_state::set_space_transition(true, snapshot.deadline_unix_ms);
    queue_refresh_request(WindowRefreshRequest::Full(WindowRefreshReason::Lifecycle));
    let controller = CONTROLLER.lock().unwrap().map(|ptr| ptr.0);
    if let Some(controller) = controller {
        unsafe {
            let _: () = msg_send![controller,
                performSelectorOnMainThread: sel!(handleSpaceTransitionSettle:),
                withObject: std::ptr::null::<AnyObject>(),
                waitUntilDone: false
            ];
        }
    }
}

pub(crate) extern "C" fn on_space_transition_settle(
    _self: *mut c_void,
    _cmd: Sel,
    _arg: *mut c_void,
) {
    crate::callback_guard::void("on_space_transition_settle", finish_space_transition_settle);
}

fn finish_space_transition_settle() {
    if crate::space_transition::settle_if_due() {
        crate::e2e_state::set_space_transition(false, 0);
        crate::e2e_state::record("space_transition_settled");
        crate::thumbnail::wake_capture_worker();
        let request = take_pending_refresh_request()
            .unwrap_or(WindowRefreshRequest::Full(WindowRefreshReason::Lifecycle));
        request_window_refresh_request(request);
        return;
    }
    let snapshot = crate::space_transition::snapshot();
    if snapshot.active {
        crate::e2e_state::set_space_transition(true, snapshot.deadline_unix_ms);
        crate::e2e_state::record("space_transition_started");
        if let (Some(controller), Some(deadline)) = (
            CONTROLLER.lock().unwrap().map(|ptr| ptr.0),
            snapshot.deadline,
        ) {
            let delay = deadline
                .saturating_duration_since(Instant::now())
                .as_secs_f64()
                .max(0.001);
            unsafe {
                let _: () = msg_send![controller,
                    performSelector: sel!(handleSpaceTransitionSettle:),
                    withObject: std::ptr::null::<AnyObject>(),
                    afterDelay: delay
                ];
            }
        }
    }
}

fn schedule_deferred_refresh_watchdog(generation: u64) -> bool {
    let token = {
        let _handoff = DEFERRED_REFRESH_HANDOFF_LOCK.lock().unwrap();
        let token = DEFERRED_REFRESH_HANDOFF_TOKEN.fetch_add(1, Ordering::AcqRel) + 1;
        let controller = CONTROLLER.lock().unwrap().map(|ptr| ptr.0);
        let Some(controller) = controller else {
            return false;
        };
        unsafe {
            let _: () = msg_send![
                controller,
                performSelector: sel!(handleWindowRefresh:),
                withObject: std::ptr::null::<AnyObject>(),
                afterDelay: 0.08f64
            ];
        }
        token
    };

    if let Err(error) = thread::Builder::new()
        .name("window-refresh-watchdog".into())
        .spawn(move || {
            thread::sleep(DEFERRED_REFRESH_WATCHDOG_TIMEOUT);
            recover_stalled_deferred_refresh(generation, token);
        })
    {
        log_debug!(
            "[windows] deferred refresh watchdog unavailable generation={} error={}",
            generation,
            error
        );
        return false;
    }
    true
}

fn recover_stalled_deferred_refresh(generation: u64, token: u64) -> bool {
    let _handoff = DEFERRED_REFRESH_HANDOFF_LOCK.lock().unwrap();
    if DEFERRED_REFRESH_HANDOFF_TOKEN.load(Ordering::Acquire) != token
        || !WINDOW_REFRESH_IN_FLIGHT.load(Ordering::Acquire)
    {
        return false;
    }
    let removed = {
        let mut result = WINDOW_REFRESH_RESULT.lock().unwrap();
        if result
            .as_ref()
            .is_some_and(|pending| pending.generation == generation)
        {
            result.take().is_some()
        } else {
            false
        }
    };
    if removed {
        WINDOW_REFRESH_IN_FLIGHT.store(false, Ordering::Release);
        log_debug!(
            "[windows] deferred refresh watchdog recovered stalled result generation={}",
            generation
        );
    }
    removed
}

fn request_lifecycle_window_refresh() {
    request_window_refresh_for(WindowRefreshReason::Lifecycle);
}

/// A real hide/unhide/launch/terminate state change. It invalidates an in-flight result first: that
/// pass's immutable hidden snapshot describes the old state, and applying it after the change would
/// put the old cards back for a frame. The lifecycle request that follows is the replacement pass.
pub(crate) fn request_visibility_refresh() {
    crate::debug_assert_main_thread();
    // A visibility change during the FIRST summon must not demote the replacement to a lifecycle
    // pass: only a summon pass computes `summon_focus_key`, and the first-show commit still needs
    // it. Later visibility changes are ordinary lifecycle passes.
    let first_show_pending = with_tab_state(|state_opt| {
        state_opt
            .as_ref()
            .is_some_and(|state| state.pending_first_show)
    });
    WINDOW_REFRESH_GENERATION.fetch_add(1, Ordering::AcqRel);
    request_window_refresh_for(visibility_refresh_reason(first_show_pending));
}

/// The reason a visibility-triggered replacement pass must carry: summon wins while the first show
/// is still pending, lifecycle otherwise.
fn visibility_refresh_reason(first_show_pending: bool) -> WindowRefreshReason {
    if first_show_pending {
        WindowRefreshReason::Summon
    } else {
        WindowRefreshReason::Lifecycle
    }
}

fn request_focused_window_refresh(pid: i32, window_id: u32) {
    request_window_refresh_request(WindowRefreshRequest::Focused { pid, window_id });
}

fn merge_pending_refresh_reason(reason: WindowRefreshReason) {
    let mut current = WINDOW_REFRESH_PENDING.load(Ordering::Acquire);
    loop {
        let merged =
            WindowRefreshReason::from_raw(current).map_or(reason, |pending| pending.merge(reason));
        let requested = merged as u8;
        if current == requested {
            return;
        }
        match WINDOW_REFRESH_PENDING.compare_exchange(
            current,
            requested,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return,
            Err(next) => current = next,
        }
    }
}

fn take_pending_refresh_reason() -> Option<WindowRefreshReason> {
    WindowRefreshReason::from_raw(WINDOW_REFRESH_PENDING.swap(0, Ordering::AcqRel))
}

fn take_pending_refresh_request() -> Option<WindowRefreshRequest> {
    if let Some(reason) = take_pending_refresh_reason() {
        return Some(WindowRefreshRequest::Full(reason));
    }
    WINDOW_REFRESH_PENDING_FOCUS
        .lock()
        .unwrap()
        .take()
        .map(|(pid, window_id)| WindowRefreshRequest::Focused { pid, window_id })
}

/// While a candidate invalidation stands, a directed refresh is promoted to a full one: the
/// candidate list has no valid snapshot, so the pass that can clear the mark must not be starved by
/// focus changes, and a partial list must never be what the switcher shows or commits.
fn promoted_request_under_invalidation(
    request: WindowRefreshRequest,
    candidates_invalid: bool,
) -> WindowRefreshRequest {
    match (request, candidates_invalid) {
        (WindowRefreshRequest::Focused { .. }, true) => {
            WindowRefreshRequest::Full(WindowRefreshReason::Lifecycle)
        }
        (request, _) => request,
    }
}

/// What the apply stage may do with a result while a candidate invalidation stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PolicyApply {
    /// No invalidation: apply the result normally.
    Apply,
    /// A full pass whose primary enumeration completed: apply it and clear the invalidation.
    ApplyClearing,
    /// A directed pass arrived first: adopt observation data only (scope, subscriptions, MRU
    /// memory), never the candidate list, selection or first-frame state.
    ObservationOnly,
    /// A full pass whose primary enumeration failed: adopt nothing, keep the invalidation and retry.
    Retry,
    /// The retry budget is spent: STOP the immediate retry loop but KEEP the invalidation. The
    /// lifecycle paths (the 5s backstop, any focus change promoted to a full pass) keep trying, and
    /// until a completed full pass is actually applied, no directed result may write candidates --
    /// accepting a failed enumeration as "nothing is admissible" would let the next directed pass
    /// become the whole candidate list.
    RetryBudgetExhausted,
}

/// The apply contract for one result. Pure, so the orderings (directed-first, failed full pass,
/// budget exhaustion, completed full pass) are asserted without AppKit or a real collection.
fn policy_apply_decision(
    candidates_invalid: bool,
    is_full_pass: bool,
    candidates_complete: bool,
    retries: u32,
    retry_limit: u32,
) -> PolicyApply {
    if !candidates_invalid {
        return PolicyApply::Apply;
    }
    if !is_full_pass {
        return PolicyApply::ObservationOnly;
    }
    if candidates_complete {
        return PolicyApply::ApplyClearing;
    }
    if retries < retry_limit {
        PolicyApply::Retry
    } else {
        PolicyApply::RetryBudgetExhausted
    }
}

fn queue_refresh_request(request: WindowRefreshRequest) {
    let request =
        promoted_request_under_invalidation(request, CANDIDATES_INVALID.load(Ordering::Acquire));
    match request {
        WindowRefreshRequest::Full(reason) => merge_pending_refresh_reason(reason),
        WindowRefreshRequest::Focused { pid, window_id } => {
            *WINDOW_REFRESH_PENDING_FOCUS.lock().unwrap() = Some((pid, window_id));
        }
    }
}

fn request_window_refresh_for(reason: WindowRefreshReason) {
    request_window_refresh_request(WindowRefreshRequest::Full(reason));
}

fn request_window_refresh_request(request: WindowRefreshRequest) {
    let request =
        promoted_request_under_invalidation(request, CANDIDATES_INVALID.load(Ordering::Acquire));
    if crate::space_transition::snapshot().active {
        queue_refresh_request(request);
        return;
    }
    if WINDOW_REFRESH_IN_FLIGHT.swap(true, Ordering::AcqRel) {
        queue_refresh_request(request);
        return;
    }

    let in_flight = InFlightGuard::new();
    let space_transition_generation = crate::space_transition::snapshot().generation;
    if crate::space_transition::snapshot().active {
        queue_refresh_request(request);
        drop(in_flight);
        return;
    }

    // The flag is now set and owned by the guard, which resets it on any exit that never
    // reaches the main-thread apply stage.
    start_window_refresh(request, in_flight, space_transition_generation);
}

/// Whether a card that survives the pass changed a presented flag. Keyed by window identity, not
/// by position: an MRU reorder moves the same cards to different indices, and a positional zip would
/// then pair two different windows and miss a real `app_hidden`/`minimized` flip.
fn state_changed_card_indices(old: &[WindowInfo], new: &[WindowInfo]) -> Vec<usize> {
    let old: HashMap<(i32, u32), (bool, bool)> = old
        .iter()
        .map(|window| {
            (
                (window.pid, window.window_id),
                (window.minimized, window.app_hidden),
            )
        })
        .collect();
    new.iter()
        .enumerate()
        .filter_map(|(index, window)| {
            old.get(&(window.pid, window.window_id))
                .is_some_and(|&(minimized, app_hidden)| {
                    minimized != window.minimized || app_hidden != window.app_hidden
                })
                .then_some(index)
        })
        .collect()
}

/// Prefer the exact focus key from the current summon snapshot over a cached key.  Both keys
/// can belong to the same PID when an app opens or focuses another window (for example Edge's
/// normal and InPrivate windows), so comparing only the PID is insufficient.
fn select_summon_focus_key(
    fresh: Option<(i32, u32)>,
    cached: Option<(i32, u32)>,
    windows: &[WindowInfo],
) -> Option<(i32, u32)> {
    let is_present = |key: (i32, u32)| {
        windows
            .iter()
            .any(|window| (window.pid, window.window_id) == key)
    };
    fresh
        .filter(|key| is_present(*key))
        .or_else(|| cached.filter(|key| is_present(*key)))
}

fn start_window_refresh(
    request: WindowRefreshRequest,
    in_flight: InFlightGuard,
    space_transition_generation: u64,
) {
    // Captured before the clone: an MRU bump after this instant is newer than anything this pass
    // can see, so the apply must keep it even when the pass pruned the key.
    let started_at = Instant::now();
    // Return without state: the guard resets the flag on Drop instead of leaving it stuck.
    let Some((generation, mru)) = with_tab_state(|state_opt| {
        let state = state_opt.as_ref()?;
        Some((
            WINDOW_REFRESH_GENERATION.fetch_add(1, Ordering::AcqRel) + 1,
            state.mru.clone(),
        ))
    }) else {
        return;
    };
    // Once the overlay is shown, summon-bump must NOT rewrite the frontmost window into MRU:
    // otherwise every refresh hoists it to index 0 and reorders the displayed list (the jump).
    // The not-yet-shown first frame (visible=false) still may bump once so the head is the real
    // frontmost.
    let allow_bump =
        with_tab_state(|state_opt| !state_opt.as_ref().is_some_and(|state| state.visible));

    thread::Builder::new()
        .name("window-refresh".into())
        .spawn(move || {
            performance::set_current_thread_qos(match request {
                WindowRefreshRequest::Full(WindowRefreshReason::Summon) => {
                    performance::ThreadQos::UserInitiated
                }
                WindowRefreshRequest::Full(WindowRefreshReason::Lifecycle)
                | WindowRefreshRequest::Focused { .. } => performance::ThreadQos::Utility,
            });
            let mut mru = mru;
            let (pass, replace_pid, active_key, summon_focus_key) = match request {
                WindowRefreshRequest::Full(reason) => {
                    let bump_frontmost = reason.bumps_frontmost() && allow_bump;
                    let pass = collect_windows_with_frontmost_bump(&mut mru, bump_frontmost);
                    // collect_windows_with_frontmost_bump marks the exact frontmost window as
                    // the first active item after sorting. Preserve that key for first-summon
                    // selection; lifecycle refreshes intentionally do not provide this value.
                    let summon_focus_key = if bump_frontmost {
                        pass.windows
                            .iter()
                            .find(|window| window.is_active)
                            .map(|window| (window.pid, window.window_id))
                    } else {
                        None
                    };
                    (pass, None, None, summon_focus_key)
                }
                WindowRefreshRequest::Focused { pid, window_id } => {
                    match collect_windows_for_pid(&mut mru, pid, window_id) {
                        Some(collected) => {
                            let active_key = collected
                                .windows
                                .iter()
                                .any(|window| window.window_id == window_id)
                                .then_some((pid, window_id));
                            // A directed pass that took no snapshot carries None, which the apply
                            // stage treats as "keep the current subscriptions"; it is not an
                            // empty set and must not clear the registry.
                            // A directed pass is not a candidate-set pass: it never clears the
                            // policy invalidation (only a full pass can), and `replace_pid` already
                            // says which pid it describes.
                            let pass = CollectionPass {
                                windows: collected.windows,
                                subscriptions: collected.subscriptions,
                                candidates_complete: false,
                            };
                            (pass, Some(pid), active_key, None)
                        }
                        None => {
                            // Fall back to a full snapshot when the directed AX query fails, so
                            // a transient timeout cannot erase the target app's cards. The full
                            // pass supplies the subscription set in that case.
                            log_debug!(
                                "[windows] focused refresh fallback: pid={} cgwid={}",
                                pid,
                                window_id
                            );
                            (
                                collect_windows_with_frontmost_bump(&mut mru, false),
                                None,
                                None,
                                None,
                            )
                        }
                    }
                }
            };
            // A pass that produced no subscription snapshot (a hidden app's early return is the
            // normal case) tries the agreed fallback HERE, on the worker: one full enumeration
            // for the subscription set only. Doing nothing instead would leave the observed set
            // stale for as long as the directed refreshes keep returning no snapshot.
            let subscriptions = match pass.subscriptions {
                Some(snapshot) => Some(snapshot),
                // The fallback keeps the failure/success distinction: a failed enumeration is
                // None (keep the current registry), a successful empty one is Some(vec![]).
                None => crate::window_collector::window_server_candidates_checked(),
            };
            // The pass the collection just filled on this thread: carried in the result so only the
            // apply that accepts this result publishes its observations.
            let scope_pass = crate::thumbnail::take_current_scope_pass();
            // The AX pid evidence this pass produced, carried so only an accepted result publishes it.
            let ax_pid_evidence = crate::e2e_state::take_staged_ax_pid_evidence();
            // Same hand-off for the refusal reasons: they are staged on THIS thread (the collection
            // thread), and the apply stage runs on the main thread -- reading the staging there
            // would read a thread-local no collection ever wrote.
            let rejections = crate::e2e_state::take_staged_rejections();
            let candidates_complete = pass.candidates_complete;
            *WINDOW_REFRESH_RESULT.lock().unwrap() = Some(WindowRefreshResult {
                generation,
                started_at,
                space_transition_generation,
                scope_pass,
                ax_pid_evidence,
                windows: pass.windows,
                mru,
                replace_pid,
                active_key,
                summon_focus_key,
                subscriptions,
                candidates_complete,
                rejections,
            });
            let controller = CONTROLLER.lock().unwrap().map(|ptr| ptr.0);
            if let Some(controller) = controller {
                unsafe {
                    let _: () = msg_send![controller,
                        performSelectorOnMainThread: sel!(handleWindowRefresh:),
                        withObject: std::ptr::null::<AnyObject>(),
                        waitUntilDone: false
                    ];
                }
                // The result is handed to the main-thread apply stage, which releases the flag.
                in_flight.hand_off();
            } else {
                WINDOW_REFRESH_RESULT.lock().unwrap().take();
                // Nobody will consume the result: the guard resets the flag first, then the
                // queued request is re-issued.
                drop(in_flight);
                if let Some(pending_request) = take_pending_refresh_request() {
                    request_window_refresh_request(pending_request);
                }
            }
        })
        .expect("spawn window-refresh thread");
}

fn merge_refreshed_windows(
    existing: &[WindowInfo],
    replace_pid: Option<i32>,
    mut refreshed: Vec<WindowInfo>,
) -> Vec<WindowInfo> {
    // AX is authoritative: a window enters the list only if the current snapshot's AX confirms
    // it; never resurrect from the previous list. For tab-per-surface apps (e.g. Ghostty) AX
    // reports only the focused surface, so retaining the old list would re-inject an unfocused
    // tab surface and show one window as many cards.
    if let Some(pid) = replace_pid {
        let mut merged: Vec<WindowInfo> = existing
            .iter()
            .filter(|window| window.pid != pid)
            .cloned()
            .collect();
        merged.append(&mut refreshed);
        merged
    } else {
        refreshed
    }
}

/// Keep the currently visible card order while applying refreshed window data.
///
/// MRU sorting is useful when the overlay is summoned, but replacing the order of
/// `TAB_STATE.windows` while the existing card tree remains in place breaks the
/// card-index invariant. Rebase the refreshed records onto the current order so
/// pure refreshes update metadata without moving visible cards.
fn preserve_existing_window_order(
    existing: &[WindowInfo],
    refreshed: Vec<WindowInfo>,
) -> Vec<WindowInfo> {
    let refresh_order: Vec<(i32, u32)> = refreshed
        .iter()
        .map(|window| (window.pid, window.window_id))
        .collect();
    let mut by_key: HashMap<(i32, u32), WindowInfo> = refreshed
        .into_iter()
        .map(|window| ((window.pid, window.window_id), window))
        .collect();
    let mut ordered = Vec::with_capacity(existing.len() + by_key.len());
    for current in existing {
        let key = (current.pid, current.window_id);
        if let Some(window) = by_key.remove(&key) {
            ordered.push(window);
        }
    }
    // New windows are not part of a pure reorder, but appending them makes this
    // helper safe for callers that use it across a concurrent add/remove. Keep
    // the refreshed order deterministic instead of iterating the hash map.
    for key in refresh_order {
        if let Some(window) = by_key.remove(&key) {
            ordered.push(window);
        }
    }
    ordered
}

fn selection_index_after_refresh(
    selected_key: Option<(i32, u32)>,
    previous_index: usize,
    windows: &[WindowInfo],
) -> usize {
    selected_key
        .and_then(|key| {
            windows
                .iter()
                .position(|window| (window.pid, window.window_id) == key)
        })
        .unwrap_or_else(|| previous_index.min(windows.len().saturating_sub(1)))
}

/// Selection index after a refresh: prefer the target window key over the live list index.
/// - user_picked = true: pin to target_key; keep its position if still shown, else clamp.
/// - user_picked = false: lock to the summon-time target so a refresh doesn't re-pick merely
///   because the MRU order was bumped by the frontmost window (a reorder with no add/remove).
fn select_index_after_refresh(
    user_picked: bool,
    target_key: Option<(i32, u32)>,
    live_selected_key: Option<(i32, u32)>,
    previous_index: usize,
    windows: &[WindowInfo],
) -> usize {
    let anchor = if user_picked {
        target_key
    } else {
        target_key.or(live_selected_key)
    };
    selection_index_after_refresh(anchor, previous_index, windows)
}

/// Apply a snapshot on the main thread and merge window-level MRU updates made after
/// the background task started.
fn apply_window_refresh() {
    run_apply_with_in_flight_guard(apply_window_refresh_inner);
}

fn run_apply_with_in_flight_guard(apply: impl FnOnce(InFlightGuard)) {
    apply(InFlightGuard::new());
}

fn apply_window_refresh_inner(in_flight: InFlightGuard) {
    // The flag was set by the request path and handed off stage by stage to here; this guard
    // covers any panic in this stage. Without it, callback_guard would swallow the panic into a
    // single log line while the flag stayed true forever -- the exact mirror of the bug fixed
    // above.
    if overlay_presenter().is_some_and(|p| (p.card_close_in_progress)()) {
        // Keep the snapshot pending while close reflow runs, so a refresh cannot rebuild the view tree.
        let generation = WINDOW_REFRESH_RESULT
            .lock()
            .unwrap()
            .as_ref()
            .map(|result| result.generation);
        let deferred = generation.is_some_and(schedule_deferred_refresh_watchdog);
        if deferred {
            // The snapshot stays pending for the re-entry 0.08s later, which holds the flag and
            // guards itself in turn.
            in_flight.hand_off();
        }
        return;
    }
    let Some(result) = WINDOW_REFRESH_RESULT.lock().unwrap().take() else {
        // Reset the flag first, then re-issue the queued request (the order matters).
        // If a timed-out delayed callback arrives after a newer worker has claimed the flag,
        // preserve that newer hand-off instead of clearing its in-flight state.
        if WINDOW_REFRESH_IN_FLIGHT.load(Ordering::Acquire) {
            in_flight.hand_off();
        } else if let Some(pending_request) = take_pending_refresh_request() {
            drop(in_flight);
            request_window_refresh_request(pending_request);
        }
        return;
    };
    let transition = crate::space_transition::snapshot();
    if result.generation != WINDOW_REFRESH_GENERATION.load(Ordering::Acquire)
        || transition.active
        || result.space_transition_generation != transition.generation
    {
        queue_refresh_request(WindowRefreshRequest::Full(WindowRefreshReason::Lifecycle));
        drop(in_flight);
        if !transition.active {
            if let Some(pending_request) = take_pending_refresh_request() {
                request_window_refresh_request(pending_request);
            }
        }
        return;
    }

    let scope_pass = result.scope_pass;
    let ax_pid_evidence = result.ax_pid_evidence;
    // Read before the closure consumes the result: the evidence is published per pass kind.
    let applied_replace_pid = result.replace_pid;
    let summon_focus_key = result.summon_focus_key;
    // Carried by the collection pass itself. This used to enumerate every window again here on
    // the main thread, right after the worker had already enumerated them.
    //
    // None = the pass produced no snapshot. That keeps the current subscriptions rather than
    // clearing them: an unavailable snapshot is not evidence that nothing should be watched.
    let subscriptions = result.subscriptions;

    // Candidate-policy invalidation: the candidate list has no valid snapshot for the current
    // policy. See `policy_apply_decision` for the contract; every branch below returns before the
    // candidate list, selection or first-frame state can be written by a partial or failed pass.
    let policy_decision = policy_apply_decision(
        CANDIDATES_INVALID.load(Ordering::Acquire),
        applied_replace_pid.is_none(),
        result.candidates_complete,
        POLICY_FULL_RETRIES.load(Ordering::Acquire),
        POLICY_FULL_RETRY_LIMIT,
    );
    match policy_decision {
        PolicyApply::ObservationOnly => {
            // A directed pass arrived while the invalidation stands. Its observations stay current;
            // the candidates do not (a focus change must not make one app's windows the whole list,
            // which the 0.12s deadline or a fast release could then show or commit).
            let mru_update = result.mru;
            let started_at = result.started_at;
            let prune = result.replace_pid.is_none() && result.candidates_complete;
            with_tab_state(|state_opt| {
                if let Some(state) = state_opt.as_mut() {
                    state.mru = merge_refreshed_mru(&state.mru, mru_update, started_at, prune);
                }
            });
            if let Some(pass) = scope_pass {
                pass.publish();
            }
            if let Some(subscriptions) = subscriptions.as_deref() {
                crate::window_server::update_subscriptions(subscriptions);
            }
            drop(in_flight);
            return;
        }
        PolicyApply::Retry => {
            POLICY_FULL_RETRIES.fetch_add(1, Ordering::AcqRel);
            log_debug!(
                "[windows] the primary candidate enumeration failed after a policy change; retrying"
            );
            queue_refresh_request(WindowRefreshRequest::Full(WindowRefreshReason::Lifecycle));
            drop(in_flight);
            if let Some(pending_request) = take_pending_refresh_request() {
                request_window_refresh_request(pending_request);
            }
            return;
        }
        PolicyApply::RetryBudgetExhausted => {
            // Stop the immediate retry loop; the invalidation stays. A backstop or focus event will
            // start another full pass, and until one is APPLIED no directed result may write
            // candidates.
            crate::log_info!(
                "[windows] the primary candidate enumeration kept failing after {} retries; waiting for the next lifecycle pass",
                POLICY_FULL_RETRY_LIMIT
            );
            drop(in_flight);
            return;
        }
        PolicyApply::ApplyClearing | PolicyApply::Apply => {}
    }
    // Only a completed full pass that is actually applied clears the invalidation (below, after the
    // apply closure and its generation/space-transition guards accepted it).
    let clear_invalidation_after_apply = matches!(policy_decision, PolicyApply::ApplyClearing);

    let applied = crate::space_transition::while_stable(result.space_transition_generation, || {
        with_tab_state(|state_opt| {
            // Nothing to apply into: the guard resets the flag when the else branch returns.
            let state = state_opt.as_mut()?;
            let selected_key = state
                .windows
                .get(state.selected)
                .map(|window| (window.pid, window.window_id));
            let prune = result.replace_pid.is_none() && result.candidates_complete;
            let mru = merge_refreshed_mru(&state.mru, result.mru, result.started_at, prune);
            let replace_pid = result.replace_pid;
            let active_key = result.active_key;
            // A directed refresh replaces only the target PID; cards and ordering memory for every
            // other application remain intact.
            let mut sorted_windows =
                merge_refreshed_windows(&state.windows, replace_pid, result.windows);
            sort_windows_by_mru(&mut sorted_windows, &mru, std::time::Instant::now());
            if replace_pid.is_none() {
                // Re-establish one frontmost representative after a full merge so an old snapshot
                // cannot leave multiple stale is_active flags behind.
                for window in &mut sorted_windows {
                    window.is_active = false;
                }
                if let Some(first) = sorted_windows.first_mut() {
                    first.is_active = true;
                }
            } else if let Some(active_key) = active_key {
                for window in &mut sorted_windows {
                    window.is_active = (window.pid, window.window_id) == active_key;
                }
            }
            let set_changed = replace_pid.is_some() || {
                let old: HashSet<(i32, u32)> =
                    state.windows.iter().map(|w| (w.pid, w.window_id)).collect();
                let new: HashSet<(i32, u32)> = sorted_windows
                    .iter()
                    .map(|w| (w.pid, w.window_id))
                    .collect();
                old != new
            };
            // A per-card STATE change with the same window set. Minimizing a window while
            // `show_minimized` is on keeps every window key while flipping that card, and a
            // hide/unhide with `show_hidden_app_windows` on does the same for its hidden flag;
            // a consumer that only keyed off `set_changed` would never learn about either -- the
            // A2 scenario could not observe a correct Cmd+M or hidden badge. Keep this to the
            // flags a refresh can change without touching the set.
            let was_visible = state.visible;
            let windows = if was_visible && !set_changed {
                preserve_existing_window_order(&state.windows, sorted_windows)
            } else {
                sorted_windows
            };
            // `rebuild_cards` indexes the FINAL display order. Compute the affected cards after
            // restoring the old order: MRU order and display order can differ, and indexing the
            // sorted list would rebuild the wrong card for the same flip.
            let changed_indices = state_changed_card_indices(&state.windows, &windows);
            let state_refresh_changed = !changed_indices.is_empty();
            // Selection follows the target window, not the live list index:
            // - user_picked=true (user navigated): pin to selected_target_key; reorders cannot move it.
            // - user_picked=false (still the first-frame default): lock to the summon-time target so a
            //   refresh doesn't re-pick just because the MRU order was bumped by the frontmost window.
            let selected = select_index_after_refresh(
                state.user_picked,
                state.selected_target_key,
                selected_key,
                state.selected,
                &windows,
            );
            // Set-level change (windows added/removed): only this needs a full overlay rebuild. A pure
            // reorder (MRU bumped by the frontmost, surface flip) only updates data without rebuilding
            // the list — otherwise the overlay "keeps jumping after it opened". A directed refresh
            // (replace_pid) swapping a PID's cards also counts as a set change.
            state.windows = windows;
            WINDOW_COUNT.store(state.windows.len(), std::sync::atomic::Ordering::Release);
            state.selected = selected;
            state.mru = mru;
            if state.windows.is_empty() {
                state.visible = false;
            }
            Some((
                was_visible,
                set_changed,
                state_refresh_changed,
                changed_indices,
            ))
        })
    });
    let (was_visible, set_changed, state_refresh_changed, changed_indices) = match applied {
        Some(Some(applied)) => applied,
        Some(None) => return,
        None => {
            let transition = crate::space_transition::snapshot();
            queue_refresh_request(WindowRefreshRequest::Full(WindowRefreshReason::Lifecycle));
            drop(in_flight);
            if !transition.active {
                if let Some(pending_request) = take_pending_refresh_request() {
                    request_window_refresh_request(pending_request);
                }
            }
            return;
        }
    };
    // The completed full pass was applied: the candidate list now describes the current policy, so
    // the invalidation can go (and the retry budget resets). A pass that was rejected by the
    // generation/space-transition guards or by an empty `while_stable` never reaches this point.
    if clear_invalidation_after_apply {
        CANDIDATES_INVALID.store(false, Ordering::Release);
        POLICY_FULL_RETRIES.store(0, Ordering::Release);
    }
    // The result was applied, so its scope observations are the current truth for the capture
    // pipeline. Every other path drops the guard, which discards them instead (a superseded pass
    // or a prewarm collection must never move eligibility evidence).
    if let Some(pass) = scope_pass {
        pass.publish();
    }
    // The AX evidence that labelled these cards is published with them: a full pass replaces it, a
    // directed pass updates only its own pid.
    crate::e2e_state::publish_ax_pid_evidence(ax_pid_evidence, applied_replace_pid);
    // The per-window rejection reasons travel with the same accepted result, for the same reason: a
    // superseded pass or a prewarm collection must not rewrite the evidence a frame's cards carry.
    crate::e2e_state::publish_staged_rejections(result.rejections, applied_replace_pid);
    // Which kind of pass produced the frame a scenario is looking at (and, for a directed pass, its
    // pid): a scenario proving the refresh it triggered was accepted reads this.
    crate::e2e_state::record_accepted_refresh(applied_replace_pid);
    // The snapshot is applied, so the flag can go: a panic in the rebuild/subscription steps
    // below can no longer wedge the pipeline.
    drop(in_flight);
    let pending_request = take_pending_refresh_request();
    // A2 E2E: publish the accepted candidate set whenever it changes, so a scenario can assert the
    // real candidate list for the current Space context without driving a summon (which would
    // steer focus and could move the very context under test). A Space switch that grouping
    // handles correctly leaves the set unchanged, so the context is published separately.
    if crate::e2e_state::is_enabled() {
        if set_changed {
            crate::e2e_state::record("refresh");
        } else if state_refresh_changed {
            // The candidate SET is unchanged but a per-card state is not: minimizing a window with
            // show_minimized on keeps the same window keys while flipping that card's minimized
            // flag, so a scenario waiting for the new state would otherwise never see a frame and
            // would fail a correct implementation.
            crate::e2e_state::record("state_refresh");
        }
        crate::e2e_state::record_if_space_context_changed();
    }

    // First snapshot ready: consume pending_first_show and show once (single-shot render). The
    // list is already the final post-refresh order, so the "stale then reorder" jump is gone.
    let first_show_request = with_tab_state(|state_opt| {
        if let Some(state) = state_opt.as_mut() {
            if state.pending_first_show {
                state.pending_first_show = false;
                let backward = state.pending_first_backward;
                let release_pending = state.pending_first_release;
                state.pending_first_release = false;
                Some((backward, release_pending))
            } else {
                None
            }
        } else {
            None
        }
    });
    if let Some((backward, release_pending)) = first_show_request {
        // The snapshot already resolved the current window exactly. Update the persistent focus
        // key before prepare_first_summon_state runs; otherwise a stale sibling from the same
        // app (for example Edge's previous normal window) wins over the new focused window.
        with_tab_state(|state_opt| {
            if let Some(state) = state_opt.as_mut() {
                if let Some(focus_key) =
                    select_summon_focus_key(summon_focus_key, state.focus_key, &state.windows)
                {
                    state.focus_key = Some(focus_key);
                }
            }
        });
        if release_pending {
            // Cmd was released while the first snapshot was pending. Commit the selected target
            // without ever displaying the panel; on_cmd_released cannot do this itself because
            // the panel is intentionally still invisible until the snapshot is ready.
            if let Some(presenter) = overlay_presenter() {
                (presenter.commit_first_summon)(backward);
            }
            log_debug!(
                "[overlay] summon e2e: first snapshot committed after pending release (backward={})",
                backward
            );
        } else {
            if let Some(presenter) = overlay_presenter() {
                (presenter.show_first_summon)(backward);
            }
            log_debug!(
                "[overlay] summon e2e: first snapshot shown (backward={})",
                backward
            );
        }
    }

    // Post-display-reconfiguration relayout: the window set is unchanged
    // (set_changed=false) yet screen geometry and window bounds moved; a visible
    // overlay must still re-layout to the new aspects. Scroll position is kept
    // (show_overlay clamps it into the new range) and, with the set unchanged,
    // card indices do not drift, so navigation anchors need no reset.
    let relayout_for_display_change =
        was_visible && overlay_presenter().is_some_and(|p| (p.take_display_relayout_pending)());
    if relayout_for_display_change {
        log_debug!(
            "[display] post-reconfiguration relayout applying refreshed bounds (set_changed={})",
            set_changed
        );
    }
    if set_changed && was_visible {
        if let Some(presenter) = overlay_presenter() {
            (presenter.reset_thumbnail_state)();
        }
    }
    if was_visible && (set_changed || relayout_for_display_change) {
        if let Some(presenter) = overlay_presenter() {
            (presenter.show_overlay)();
            (presenter.refresh_highlight)();
        }
    } else if was_visible && state_refresh_changed {
        // Same windows and order, only a presented flag moved: rebuild those cards in place. The
        // full show path re-selects a target screen from `is_active` and can move an already-open
        // overlay to another display for what is only a badge change.
        if let Some(presenter) = overlay_presenter() {
            (presenter.rebuild_cards)(&changed_indices);
        }
    }
    // WindowServer observes every CG candidate instead of only AX-confirmed display cards.
    // A pass that produced no subscription snapshot leaves the registry untouched rather than
    // emptying it -- including the hidden-app early return, which legitimately has no snapshot.
    if let Some(subscriptions) = subscriptions.as_deref() {
        window_server::update_subscriptions(subscriptions);
    }
    if let Some(request) = pending_request {
        request_window_refresh_request(request);
    }
}

pub(crate) extern "C" fn on_window_refresh(_self: *mut c_void, _cmd: Sel, _arg: *mut c_void) {
    crate::callback_guard::void("on_window_refresh", apply_window_refresh);
}

pub(crate) extern "C" fn on_window_server_event(_self: *mut c_void, _cmd: Sel, _arg: *mut c_void) {
    crate::callback_guard::void("on_window_server_event", on_window_server_event_inner);
}

fn on_window_server_event_inner() {
    let events = window_server::drain_main();
    let evidence_discontinuity = window_server::take_space_evidence_discontinuity();
    if events.is_empty() && !evidence_discontinuity {
        return;
    }
    if evidence_discontinuity {
        crate::space_groups::with_tracker_mut(|tracker| tracker.mark_discontinuous());
    }
    // Process destruction-related cleanup for every event, but keep the destroyed owner's
    // short-lived history until the ordered focus pass below has run: a focus event for the
    // closing window in this same batch is still ownership evidence.
    let mut destroyed_windows = Vec::new();
    for event in &events {
        match event {
            window_server::WindowServerEvent::SpaceMembership {
                space_id,
                window_id,
                joined,
            } => {
                let pid = window_server::owner_for_window_with_history(*window_id);
                if !window_server::space_membership_tracking_available() {
                    log_debug!(
                        "[spaces] membership event without tracking: window={} space={} joined={}",
                        window_id,
                        space_id,
                        joined
                    );
                }
                if window_server::space_membership_tracking_available() {
                    if let Some(pid) = pid {
                        let process_start_time_us = objc2::rc::autoreleasepool(|_| unsafe {
                            crate::app_identity::resolve_app_identity(pid).process_start_time_us
                        });
                        crate::space_groups::with_tracker_mut(|tracker| {
                            tracker.membership_delta(
                                crate::space_groups::WindowIdentity {
                                    pid,
                                    process_start_time_us,
                                    window_id: *window_id,
                                },
                                *space_id,
                                *joined,
                                std::time::Instant::now(),
                            );
                        });
                    } else {
                        log_debug!(
                            "[spaces] membership event for unknown owner: window={} space={} joined={}",
                            window_id,
                            space_id,
                            joined
                        );
                        crate::space_groups::with_tracker_mut(|tracker| {
                            tracker.note_evidence_gap()
                        });
                    }
                } else {
                    crate::space_groups::with_tracker_mut(|tracker| tracker.note_evidence_gap());
                }
            }
            window_server::WindowServerEvent::Destroyed(window_id) => {
                crate::space_groups::with_tracker_mut(|tracker| tracker.remove_window(*window_id));
            }
            _ => {}
        }
        if let window_server::WindowServerEvent::Destroyed(window_id) = event {
            destroyed_windows.push(*window_id);
            // Read the owner from the current subscription index first; CG lookup usually fails
            // after destruction, so never guess a PID for cleanup.
            if let Some(pid) = window_server::owner_for_destroyed_window(*window_id) {
                thumbnail::forget_destroyed_window(pid, *window_id);
                // The AX cache is keyed by (pid, start time, cgwid), so a window that closes while
                // its process stays alive would keep its retained AXUIElement forever; the
                // per-PID sweep only runs on process termination.
                crate::window_collector::clear_ax_window_cache_for_window(pid, *window_id);
            } else {
                log_debug!(
                    "[windows] destroyed cgwid={} has no indexed owner PID; thumbnail cleanup skipped",
                    window_id
                );
            }
            forget_non_normal_window(*window_id);
            forget_ax_identified_window(*window_id);
        }
    }
    let mut should_refresh = evidence_discontinuity;
    for event in &events {
        match event {
            window_server::WindowServerEvent::Created
            | window_server::WindowServerEvent::Destroyed(_)
            | window_server::WindowServerEvent::GeometryChanged(_)
            | window_server::WindowServerEvent::SpaceMembership { .. }
            | window_server::WindowServerEvent::SpaceTopologyChanged => {
                should_refresh = true;
            }
            window_server::WindowServerEvent::Focused(window_id, captured_at) => {
                let displayed_pid = with_tab_state(|state_opt| {
                    state_opt
                        .as_ref()
                        .and_then(|state| {
                            state
                                .windows
                                .iter()
                                .find(|window| window.window_id == *window_id)
                        })
                        .map(|window| window.pid)
                });
                let pid = displayed_pid
                    .or_else(|| window_server::owner_for_window_with_history(*window_id))
                    .or_else(|| owner_pid_for_cgwid(*window_id));
                if let Some(pid) = pid {
                    let frontmost_pid = frontmost_app_info().1;
                    // A raise waiting for this window has just delivered: record it before anything
                    // else can decide the switch is still pending.
                    crate::window_collector::note_focused_window(*window_id, pid, *captured_at);
                    log_debug!(
                        "[windows] focused event: cgwid={} pid={} displayed={} frontmost={}",
                        window_id,
                        pid,
                        displayed_pid.is_some(),
                        frontmost_pid == pid
                    );
                    if destroyed_windows.contains(window_id) {
                        // Ownership evidence above must survive, but a destroyed window must not be
                        // written back into MRU, thumbnails or directed refresh work.
                        continue;
                    }
                    if frontmost_pid == pid {
                        let activation_token = window_server::activation_token(pid);
                        if window_server::focus_should_bump(pid, *window_id) {
                            with_tab_state(|state_opt| {
                                if let Some(state) = state_opt.as_mut() {
                                    // Anchor the focus key only for an AX-confirmed, shown window; an
                                    // undisplayed CG surface (the other Ghostty tab) must not be anchored.
                                    best_effort_bump_focus_key(state, pid, *window_id);
                                }
                            });
                            // A same-app window switch brings no new app-activation
                            // notification, so the activation token may have expired away;
                            // mint one here so externally driven window switches also
                            // refresh the thumbnail.
                            let activated_at = activation_token.unwrap_or_else(|| {
                                crate::window_collector::note_app_activated(pid)
                            });
                            thumbnail::refresh_after_activation(pid, *window_id, activated_at);
                        }
                        if displayed_pid.is_none() {
                            // Track an undisplayed CG window too, but only let a directed AX refresh
                            // promote it into the card list after confirmation.
                            log_debug!(
                                "[windows] focused unlisted cgwid={} pid={}; directed refresh",
                                window_id,
                                pid
                            );
                            request_focused_window_refresh(pid, *window_id);
                        }
                    }
                } else {
                    log_debug!(
                        "[windows] focused cgwid={} has no known owner PID",
                        window_id
                    );
                }
            }
        }
    }
    for window_id in destroyed_windows {
        window_server::forget_destroyed_window_owner(window_id);
    }
    if should_refresh {
        request_lifecycle_window_refresh();
    }
}

// Bump (pid, cgwid) into MRU, anchoring the focus key only when the window is actually shown
// in the current display list. An undisplayed CG surface (the other Ghostty tab of a
// single-window multi-tab app) is never anchored, so the first frame cannot mismatch and show
// "switched to tab A but tab B appears". Caller must hold TAB_STATE.
pub(crate) fn best_effort_bump_focus_key(state: &mut AppState, pid: i32, cgwid: u32) {
    bump_window_mru(&mut state.mru, pid, cgwid);
    let shown = state
        .windows
        .iter()
        .any(|window| window.pid == pid && window.window_id == cgwid);
    if shown {
        state.focus_key = Some((pid, cgwid));
    }
}

#[cfg(test)]
mod tests {
    use super::{
        merge_refreshed_mru, merge_refreshed_windows, policy_apply_decision,
        preserve_existing_window_order, promoted_request_under_invalidation,
        run_apply_with_in_flight_guard, selection_index_after_refresh, state_changed_card_indices,
        visibility_refresh_reason, PolicyApply, WindowRefreshReason, WindowRefreshRequest,
        WindowRefreshResult,
    };
    use crate::window_collector::WindowInfo;
    use std::collections::HashMap;
    use std::sync::{LazyLock, Mutex};
    use std::time::{Duration, Instant};

    static IN_FLIGHT_TEST_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

    #[test]
    fn the_pass_prune_reaches_the_live_mru_without_losing_a_later_bump() {
        let now = Instant::now();
        let started = now.checked_sub(Duration::from_millis(100)).unwrap();
        let old = started.checked_sub(Duration::from_secs(10)).unwrap();
        let mut state = HashMap::new();
        state.insert((1, 10), old); // dead: the pass pruned it
        state.insert((2, 20), old); // live
        state.insert((3, 30), now); // bumped after the pass started looking
        let mut refreshed = HashMap::new();
        refreshed.insert((2, 20), old);
        refreshed.insert((4, 40), old); // discovered by this pass

        let merged = merge_refreshed_mru(&state, refreshed, started, true);
        assert!(
            !merged.contains_key(&(1, 10)),
            "the pruned entry must not survive in the live map"
        );
        assert_eq!(
            merged.get(&(2, 20)),
            Some(&old),
            "a live entry is carried by the result"
        );
        assert_eq!(
            merged.get(&(3, 30)),
            Some(&now),
            "a bump after the request started must survive the prune"
        );
        assert_eq!(
            merged.get(&(4, 40)),
            Some(&old),
            "a window first seen by this pass is kept"
        );
    }

    #[test]
    fn a_directed_pass_never_deletes_mru_entries() {
        let now = Instant::now();
        let started = now.checked_sub(Duration::from_millis(100)).unwrap();
        let old = started.checked_sub(Duration::from_secs(10)).unwrap();
        let mut state = HashMap::new();
        state.insert((1, 10), old);
        // A directed pass for the same pid while its window was momentarily transparent: the key
        // is absent from its map, but that is not proof the window is gone.
        let refreshed = HashMap::new();
        let merged = merge_refreshed_mru(&state, refreshed, started, false);
        assert_eq!(merged.get(&(1, 10)), Some(&old));
    }

    #[test]
    fn a_newer_state_timestamp_wins_over_the_pass_value() {
        let now = Instant::now();
        let started = now.checked_sub(Duration::from_millis(100)).unwrap();
        let pass_value = started.checked_sub(Duration::from_secs(1)).unwrap();
        let mut state = HashMap::new();
        state.insert((1, 10), now);
        let mut refreshed = HashMap::new();
        refreshed.insert((1, 10), pass_value);

        let merged = merge_refreshed_mru(&state, refreshed, started, true);
        assert_eq!(merged.get(&(1, 10)), Some(&now));
    }

    /// A policy invalidation must NOT take the result that a main-thread callback may already have
    /// been posted for. Taking it left that callback with nothing to consume: it handed the in-flight
    /// flag off to a later stage that never ran, so the flag stayed set and every later summon, focus
    /// event and backstop could only queue -- the refresh pipeline stopped for good.
    #[test]
    fn a_visibility_refresh_keeps_the_first_summon_priority() {
        assert_eq!(visibility_refresh_reason(true), WindowRefreshReason::Summon);
        assert_eq!(
            visibility_refresh_reason(false),
            WindowRefreshReason::Lifecycle
        );
    }

    #[test]
    fn a_policy_invalidation_leaves_the_delivered_result_to_its_callback() {
        use super::{
            mark_policy_invalidated, CANDIDATES_INVALID, POLICY_FULL_RETRIES,
            WINDOW_REFRESH_GENERATION, WINDOW_REFRESH_RESULT,
        };
        use std::sync::atomic::Ordering;

        let _lock = IN_FLIGHT_TEST_LOCK.lock().unwrap();
        let generation_before = WINDOW_REFRESH_GENERATION.load(Ordering::Acquire);
        *WINDOW_REFRESH_RESULT.lock().unwrap() = Some(WindowRefreshResult {
            generation: generation_before,
            started_at: Instant::now(),
            space_transition_generation: 0,
            scope_pass: None,
            ax_pid_evidence: None,
            windows: Vec::new(),
            mru: HashMap::new(),
            replace_pid: None,
            active_key: None,
            summon_focus_key: None,
            subscriptions: None,
            candidates_complete: true,
            rejections: Vec::new(),
        });
        mark_policy_invalidated();
        assert!(
            CANDIDATES_INVALID.load(Ordering::Acquire),
            "the invalidation is marked"
        );
        assert_eq!(
            WINDOW_REFRESH_GENERATION.load(Ordering::Acquire),
            generation_before + 1,
            "in-flight results become stale"
        );
        assert!(
            WINDOW_REFRESH_RESULT.lock().unwrap().is_some(),
            "the posted callback still owns the result it will reject by generation and release"
        );
        // Leave the shared statics as this test found them.
        WINDOW_REFRESH_RESULT.lock().unwrap().take();
        CANDIDATES_INVALID.store(false, Ordering::Release);
        POLICY_FULL_RETRIES.store(0, Ordering::Release);
    }

    /// The candidate-policy apply contract, ordering by ordering. These are the cases a policy
    /// change can meet: a directed pass arriving first (observation only), a full pass whose primary
    /// enumeration failed (retry, then a bounded give-up), and a completed full pass (apply and
    /// clear). Without the directed case a focus change could become the whole candidate list and a
    /// fast release could commit it; without the failed case an enumeration failure would read as
    /// "nothing is admissible".
    #[test]
    fn the_policy_apply_contract_covers_every_ordering() {
        // No invalidation: everything applies as before.
        assert_eq!(
            policy_apply_decision(false, true, true, 0, 3),
            PolicyApply::Apply
        );
        assert_eq!(
            policy_apply_decision(false, false, false, 0, 3),
            PolicyApply::Apply
        );
        // Invalidated + directed pass: observations only, whatever its completeness says.
        assert_eq!(
            policy_apply_decision(true, false, false, 0, 3),
            PolicyApply::ObservationOnly
        );
        assert_eq!(
            policy_apply_decision(true, false, true, 0, 3),
            PolicyApply::ObservationOnly
        );
        // Invalidated + full pass whose primary enumeration completed: apply and clear.
        assert_eq!(
            policy_apply_decision(true, true, true, 0, 3),
            PolicyApply::ApplyClearing
        );
        // Invalidated + failed primary enumeration: retry inside the budget; once the budget is
        // spent the invalidation STAYS (the next lifecycle pass tries again), only the immediate
        // retry loop stops.
        assert_eq!(
            policy_apply_decision(true, true, false, 0, 3),
            PolicyApply::Retry
        );
        assert_eq!(
            policy_apply_decision(true, true, false, 2, 3),
            PolicyApply::Retry
        );
        assert_eq!(
            policy_apply_decision(true, true, false, 3, 3),
            PolicyApply::RetryBudgetExhausted
        );
    }

    /// While the invalidation stands a focus change must not start a directed pass: the pass that
    /// can clear the mark is the full one, and a partial list must never precede it.
    #[test]
    fn a_focused_request_is_promoted_while_the_candidates_are_invalid() {
        let focused = WindowRefreshRequest::Focused {
            pid: 7,
            window_id: 20,
        };
        assert_eq!(
            promoted_request_under_invalidation(focused, true),
            WindowRefreshRequest::Full(WindowRefreshReason::Lifecycle)
        );
        assert_eq!(promoted_request_under_invalidation(focused, false), focused);
        let full = WindowRefreshRequest::Full(WindowRefreshReason::Summon);
        assert_eq!(promoted_request_under_invalidation(full, true), full);
    }

    fn window(pid: i32, window_id: u32) -> WindowInfo {
        WindowInfo {
            pid,
            window_id,
            app_name: format!("App {pid}"),
            window_title: format!("Window {window_id}"),
            icon_path: None,
            is_active: false,
            minimized: false,
            app_hidden: false,
            fullscreen: false,
            on_other_desktop: false,
            bounds: (0.0, 0.0, 100.0, 100.0),
            state: Default::default(),
        }
    }

    #[test]
    fn a_reordered_card_with_a_hidden_flip_is_still_a_state_change() {
        let mut a = window(1, 10);
        let mut b = window(2, 20);
        let old = vec![a.clone(), b.clone()];
        // B moves to the front and becomes hidden; a positional zip would pair A with B and miss it.
        b.app_hidden = true;
        let new = vec![b, a.clone()];
        assert_eq!(state_changed_card_indices(&old, &new), vec![0]);

        // The same cards in a different order with no flag change are not a state change.
        let reordered = vec![window(2, 20), window(1, 10)];
        assert!(state_changed_card_indices(&old, &reordered).is_empty());

        a.minimized = true;
        assert_eq!(
            state_changed_card_indices(&old, &[a, window(2, 20)]),
            vec![0]
        );

        // The rebuild consumes the FINAL display order, not the MRU order: with the old order
        // preserved, B's hidden flip is index 1 even though B was index 0 in the sorted list.
        let mut b_hidden = window(2, 20);
        b_hidden.app_hidden = true;
        let final_order = preserve_existing_window_order(&old, vec![b_hidden, window(1, 10)]);
        assert_eq!(state_changed_card_indices(&old, &final_order), vec![1]);
    }

    #[test]
    fn in_flight_guard_releases_the_flag_unless_it_is_handed_off() {
        use super::{InFlightGuard, WINDOW_REFRESH_IN_FLIGHT};
        use std::panic::{catch_unwind, AssertUnwindSafe};
        use std::sync::atomic::Ordering;

        let _lock = IN_FLIGHT_TEST_LOCK.lock().unwrap();

        // A panic before the hand-off (the shape the main-thread debug assertion takes) must
        // reset the flag; otherwise one panic silences the pipeline for good and a dead app's
        // card stays in the switcher.
        let panicked = catch_unwind(AssertUnwindSafe(|| {
            WINDOW_REFRESH_IN_FLIGHT.store(true, Ordering::Release);
            let _guard = InFlightGuard::new();
            panic!("simulated refresh setup failure");
        }));
        assert!(panicked.is_err());
        assert!(!WINDOW_REFRESH_IN_FLIGHT.load(Ordering::Acquire));

        // After a successful hand-off the flag stays set for the next stage to release: the
        // worker to the main-thread apply, or apply to its deferred re-entry during a card-close
        // transition. Apply wraps itself in the same guard, so the post-hand-off stage cannot
        // wedge either.
        WINDOW_REFRESH_IN_FLIGHT.store(true, Ordering::Release);
        InFlightGuard::new().hand_off();
        assert!(WINDOW_REFRESH_IN_FLIGHT.load(Ordering::Acquire));
        WINDOW_REFRESH_IN_FLIGHT.store(false, Ordering::Release);
    }

    #[test]
    fn deferred_refresh_watchdog_recovers_only_the_matching_result() {
        use super::{
            recover_stalled_deferred_refresh, DEFERRED_REFRESH_HANDOFF_TOKEN,
            WINDOW_REFRESH_IN_FLIGHT, WINDOW_REFRESH_RESULT,
        };
        use std::sync::atomic::Ordering;

        let _lock = IN_FLIGHT_TEST_LOCK.lock().unwrap();
        let generation = 41;
        let token = 7;
        DEFERRED_REFRESH_HANDOFF_TOKEN.store(token, Ordering::Release);
        WINDOW_REFRESH_IN_FLIGHT.store(true, Ordering::Release);
        *WINDOW_REFRESH_RESULT.lock().unwrap() = Some(WindowRefreshResult {
            generation,
            started_at: Instant::now(),
            space_transition_generation: 0,
            // No observations: these tests exercise the deferred-handoff bookkeeping.
            scope_pass: None,
            ax_pid_evidence: None,
            windows: Vec::new(),
            mru: HashMap::new(),
            replace_pid: None,
            active_key: None,
            summon_focus_key: None,
            subscriptions: None,
            candidates_complete: true,
            rejections: Vec::new(),
        });

        assert!(recover_stalled_deferred_refresh(generation, token));
        assert!(!WINDOW_REFRESH_IN_FLIGHT.load(Ordering::Acquire));
        assert!(WINDOW_REFRESH_RESULT.lock().unwrap().is_none());

        WINDOW_REFRESH_IN_FLIGHT.store(true, Ordering::Release);
        *WINDOW_REFRESH_RESULT.lock().unwrap() = Some(WindowRefreshResult {
            generation,
            started_at: Instant::now(),
            space_transition_generation: 0,
            // No observations: these tests exercise the deferred-handoff bookkeeping.
            scope_pass: None,
            ax_pid_evidence: None,
            windows: Vec::new(),
            mru: HashMap::new(),
            replace_pid: None,
            active_key: None,
            summon_focus_key: None,
            subscriptions: None,
            candidates_complete: true,
            rejections: Vec::new(),
        });
        assert!(!recover_stalled_deferred_refresh(generation, token + 1));
        assert!(WINDOW_REFRESH_IN_FLIGHT.load(Ordering::Acquire));
        WINDOW_REFRESH_RESULT.lock().unwrap().take();
        WINDOW_REFRESH_IN_FLIGHT.store(false, Ordering::Release);
    }

    #[test]
    fn apply_guard_releases_after_an_apply_panic_and_preserves_new_handoff() {
        use super::{InFlightGuard, WINDOW_REFRESH_IN_FLIGHT};
        use std::sync::atomic::Ordering;

        let _lock = IN_FLIGHT_TEST_LOCK.lock().unwrap();
        WINDOW_REFRESH_IN_FLIGHT.store(true, Ordering::Release);
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            run_apply_with_in_flight_guard(|_in_flight| {
                panic!("simulated apply failure");
            });
        }));
        assert!(panicked.is_err());
        assert!(!WINDOW_REFRESH_IN_FLIGHT.load(Ordering::Acquire));

        // A delayed callback with no result must not clear a newer hand-off.
        WINDOW_REFRESH_IN_FLIGHT.store(true, Ordering::Release);
        let guard = InFlightGuard::new();
        if WINDOW_REFRESH_IN_FLIGHT.load(Ordering::Acquire) {
            guard.hand_off();
        }
        assert!(WINDOW_REFRESH_IN_FLIGHT.load(Ordering::Acquire));
        WINDOW_REFRESH_IN_FLIGHT.store(false, Ordering::Release);
    }

    #[test]
    fn lifecycle_refresh_does_not_bump_frontmost() {
        assert!(!WindowRefreshReason::Lifecycle.bumps_frontmost());
        assert!(WindowRefreshReason::Summon.bumps_frontmost());
    }

    #[test]
    fn pending_refresh_keeps_summon_priority() {
        assert_eq!(
            WindowRefreshReason::Lifecycle.merge(WindowRefreshReason::Lifecycle),
            WindowRefreshReason::Lifecycle
        );
        assert_eq!(
            WindowRefreshReason::Lifecycle.merge(WindowRefreshReason::Summon),
            WindowRefreshReason::Summon
        );
        assert_eq!(
            WindowRefreshReason::Summon.merge(WindowRefreshReason::Lifecycle),
            WindowRefreshReason::Summon
        );
    }

    #[test]
    fn focused_refresh_replaces_only_the_target_pid() {
        let existing = vec![window(10, 100), window(20, 200), window(10, 101)];
        let refreshed = vec![window(10, 102), window(10, 103)];

        let merged = merge_refreshed_windows(&existing, Some(10), refreshed);
        let keys: Vec<(i32, u32)> = merged
            .iter()
            .map(|window| (window.pid, window.window_id))
            .collect();

        assert_eq!(keys, vec![(20, 200), (10, 102), (10, 103)]);
    }

    #[test]
    fn full_refresh_is_ax_authoritative() {
        let existing = vec![window(10, 100), window(20, 200)];
        let refreshed = vec![window(20, 200)];

        let merged = merge_refreshed_windows(&existing, None, refreshed);
        let keys: Vec<(i32, u32)> = merged
            .iter()
            .map(|window| (window.pid, window.window_id))
            .collect();

        assert_eq!(keys, vec![(20, 200)]);
    }

    #[test]
    fn visible_refresh_preserves_existing_order_but_uses_refreshed_records() {
        let existing = vec![window(1, 10), window(2, 20), window(3, 30), window(4, 40)];
        let mut refreshed = vec![window(4, 40), window(1, 10), window(2, 20), window(3, 30)];
        refreshed[0].window_title = "updated Edge".into();

        let ordered = preserve_existing_window_order(&existing, refreshed);
        let keys: Vec<(i32, u32)> = ordered
            .iter()
            .map(|window| (window.pid, window.window_id))
            .collect();

        assert_eq!(keys, vec![(1, 10), (2, 20), (3, 30), (4, 40)]);
        assert_eq!(ordered[3].window_title, "updated Edge");
    }

    #[test]
    fn visible_order_helper_drops_removed_windows_and_appends_new_windows() {
        let existing = vec![window(1, 10), window(2, 20), window(3, 30)];
        let refreshed = vec![window(4, 40), window(3, 30), window(1, 10)];

        let ordered = preserve_existing_window_order(&existing, refreshed);
        let keys: Vec<(i32, u32)> = ordered
            .iter()
            .map(|window| (window.pid, window.window_id))
            .collect();

        assert_eq!(keys, vec![(1, 10), (3, 30), (4, 40)]);
    }

    #[test]
    fn fresh_summon_focus_key_overrides_stale_same_pid_key() {
        let windows = vec![window(23199, 2837), window(23199, 13512)];

        let selected =
            super::select_summon_focus_key(Some((23199, 13512)), Some((23199, 2837)), &windows);

        assert_eq!(selected, Some((23199, 13512)));
    }

    #[test]
    fn summon_focus_key_falls_back_to_cached_present_key() {
        let windows = vec![window(23199, 2837), window(23199, 13512)];

        let selected = super::select_summon_focus_key(None, Some((23199, 2837)), &windows);

        assert_eq!(selected, Some((23199, 2837)));
    }

    #[test]
    fn known_window_is_removed_when_its_cg_window_is_gone() {
        let existing = vec![window(10, 100), window(20, 200)];
        let refreshed = vec![window(20, 200)];

        let merged = merge_refreshed_windows(&existing, None, refreshed);
        let keys: Vec<(i32, u32)> = merged
            .iter()
            .map(|window| (window.pid, window.window_id))
            .collect();

        assert_eq!(keys, vec![(20, 200)]);
    }

    #[test]
    fn minimized_known_window_is_not_retained_when_hidden_windows_are_disabled() {
        let mut minimized = window(10, 100);
        minimized.minimized = true;
        let existing = vec![minimized];

        let merged = merge_refreshed_windows(&existing, None, Vec::new());

        assert!(merged.is_empty());
    }

    #[test]
    fn focused_refresh_drops_omitted_sibling() {
        let existing = vec![window(10, 100), window(10, 101), window(20, 200)];
        let refreshed = vec![window(10, 102)];

        let merged = merge_refreshed_windows(&existing, Some(10), refreshed);
        let keys: Vec<(i32, u32)> = merged
            .iter()
            .map(|window| (window.pid, window.window_id))
            .collect();

        assert_eq!(keys, vec![(20, 200), (10, 102)]);
    }

    #[test]
    fn refresh_selection_follows_the_exact_window_key_after_reordering() {
        let windows = vec![window(20, 200), window(10, 100), window(10, 101)];

        assert_eq!(
            selection_index_after_refresh(Some((10, 101)), 0, &windows),
            2
        );
    }

    #[test]
    fn refresh_selection_keeps_the_previous_slot_when_the_key_is_gone() {
        let windows = vec![window(20, 200), window(10, 100)];

        assert_eq!(
            selection_index_after_refresh(Some((10, 999)), 3, &windows),
            1
        );
    }
}
