//! Dock hover previews: the public surface and the main-thread orchestration.
//!
//! The feature is one interaction: hovering an application tile in the Dock shows that app's
//! windows as thumbnail cards above the Dock. This module owns the lifetime and the timing; the
//! observer thread owns Accessibility, the collector thread owns window discovery, and `panel`
//! owns every view.
//!
//! Threading: every function here except the observer's sink and the collector's thread runs on the
//! AppKit main thread. The two background paths deliver plain data through a queue and wake the
//! main thread with one `performSelectorOnMainThread:` hop; a run-loop tick then makes every
//! decision, so the panel and its timers have exactly one owner.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use objc2::runtime::AnyObject;
use objc2::{class, msg_send, sel};

use crate::dock_preview::decisions::{CloseDecision, SwitchDecision, TICK_INTERVAL};
use crate::dock_preview::layout::{DockEdge, PointerZone, Rect};
use crate::dock_preview::observer::{DockEvent, Selection};
use crate::dock_preview::peek::{
    ClearReason, Frontmost, Mod, PeekDecision, PeekInput, PeekTarget, PeekWatch,
};
use crate::dock_preview::windows::CollectedWindows;
use crate::ffi::{make_nsstring, MainThreadSlot};
use crate::{log_debug, log_info};

mod decisions;
mod dock_click;
mod layout;
mod observer;
mod panel;
mod peek;
mod reveal;
mod windows;

static ENABLED: AtomicBool = AtomicBool::new(false);
/// Observer generation. An event produced under an older generation belongs to a retired
/// subscription and must not reach the panel.
static SESSION: AtomicU64 = AtomicU64::new(0);
/// Hover request generation: a new value invalidates every collector result and capture request
/// made for the previous panel.
static REQUEST: AtomicU64 = AtomicU64::new(0);
static EVENT_POSTED: AtomicBool = AtomicBool::new(false);

static EVENTS: LazyLock<Mutex<Vec<DockEvent>>> = LazyLock::new(|| Mutex::new(Vec::new()));
type CollectorResult = (u64, Option<CollectedWindows>);
static RESULTS: LazyLock<Mutex<Vec<CollectorResult>>> = LazyLock::new(|| Mutex::new(Vec::new()));
static PENDING_OPEN: LazyLock<Mutex<Option<PendingOpen>>> = LazyLock::new(|| Mutex::new(None));
static CURRENT_APP: LazyLock<Mutex<Option<CurrentApp>>> = LazyLock::new(|| Mutex::new(None));
static CLOSE_PHASE: LazyLock<Mutex<Option<decisions::ClosePhase>>> =
    LazyLock::new(|| Mutex::new(None));

/// Whether a smoke case has switched the controlled room on (see `visible_frame_of`).
static SMOKE_ROOM_H: AtomicBool = AtomicBool::new(false);
/// A panel opened through a development entry (`dev_show_windows`/`dev_show_synthetic`) is pinned
/// open: the smoke drives it with synthetic pointer positions, and the real close decision --
/// which reads the REAL pointer, never inside the panel in a smoke run -- would fade it out from
/// under the assertions. Nothing the smoke asserts is the close decision itself; that decision is
/// covered by its pure unit tests. Cleared when the panel hides, so a later observer-opened panel
/// in the same process closes normally.
static DEV_PANEL_PINNED: AtomicBool = AtomicBool::new(false);
/// The room the next development case opens with, when a smoke case set one (see `set_case_room`).
static CASE_ROOM_H: Mutex<Option<f64>> = Mutex::new(None);
static CASE_ROOM_W: Mutex<Option<f64>> = Mutex::new(None);
/// The Dock tile the observer last reported. A collector result is applied only while this still
/// names the same app: a slow Accessibility pass must not open a preview the pointer has left.
static DOCK_SELECTION: LazyLock<Mutex<Option<(i32, bool)>>> = LazyLock::new(|| Mutex::new(None));
/// AX close attempts launched off the main thread. The epoch is the owning panel's generation, not
/// merely the global hover epoch: a neighbour hover may allocate the latter while this panel stays.
static CLOSE_RESULTS: LazyLock<Mutex<Vec<CloseOutcome>>> = LazyLock::new(|| Mutex::new(Vec::new()));
/// Activation checks that had to run off the main thread: (request epoch, pid, wid, ok, minimized,
/// other desktop).
type ActivationResult = (u64, u64, i32, u32, bool, bool, bool);
static ACTIVATE_RESULTS: LazyLock<Mutex<Vec<ActivationResult>>> =
    LazyLock::new(|| Mutex::new(Vec::new()));

struct CloseOutcome {
    request: u64,
    pid: i32,
    wid: u32,
    accepted: bool,
}
static DOCK_STATE: LazyLock<Mutex<DockState>> = LazyLock::new(|| Mutex::new(DockState::default()));
/// What the collector run for one request was asked for: needed to place its result, because the
/// hover path's pending entry is consumed before the collector returns and the development path
/// never had one.
static COLLECT_CONTEXT: LazyLock<Mutex<Option<CollectContext>>> =
    LazyLock::new(|| Mutex::new(None));
static OBSERVER: MainThreadSlot<Option<observer::ObserverHandle>> =
    unsafe { MainThreadSlot::new(None) };
static TICK_TIMER: MainThreadSlot<Option<*mut AnyObject>> = unsafe { MainThreadSlot::new(None) };
/// Keeps an auto-hidden Dock on screen while the panel is open (see `reveal`).
static DOCK_REVEAL: MainThreadSlot<Option<reveal::Handle>> = unsafe { MainThreadSlot::new(None) };
/// Reports the Dock's own mouse presses, so a press on the previewed icon closes the preview before
/// the switch starts (see `dock_click`).
static DOCK_CLICK: MainThreadSlot<Option<dock_click::Handle>> =
    unsafe { MainThreadSlot::new(None) };
/// A press on the Dock was reported from the watcher thread and the main thread has not handled it
/// yet. The value is the observer session the press belongs to (0 = nothing pending): a press
/// reported while an older session was current must not act on the new one.
static DOCK_CLICK_PENDING: AtomicU64 = AtomicU64::new(0);
/// The Dock tile hit lane a press dismissed, with the app it belonged to. While the pointer stays
/// in that lane no preview opens again: Windows does not re-show the flyout for the button it
/// just closed, and the Dock keeps reporting the same selected tile after a click. A notification for another app
/// (or for a non-app tile) means the pointer moved on, and the tick also clears the latch as soon as
/// the pointer leaves the tile.
static DISMISSED_TILE: LazyLock<Mutex<Option<(i32, TileHit)>>> = LazyLock::new(|| Mutex::new(None));
/// The last press on the Dock. A press can reach the main thread in the same turn as the hover
/// notification for the tile it pressed, when there is no panel, pending open or collection yet; the
/// session, point and time are what let the open that follows recognize that press.
static DOCK_PRESS: LazyLock<Mutex<Option<DockPress>>> = LazyLock::new(|| Mutex::new(None));
/// Presses that dismissed a preview. `--e2e-state` publishes it as a delta so a scenario can tell a
/// press-dismissal from a hover-leave one instead of reading a single overwritten event name.
static PRESS_DISMISSALS: AtomicU64 = AtomicU64::new(0);
/// How many previews were shown, monotonic: a scenario that clicks the Dock icon asserts this does not
/// move across the click, so a reopen shorter than any sampling interval cannot hide between samples.
static PREVIEW_OPENS: AtomicU64 = AtomicU64::new(0);

/// Whether hovering a preview card may bring its window forward (`[dock_preview] peek_on_hover`).
/// Mirrored from the config so the tick does not take the config read lock twenty times a second.
static PEEK_ENABLED: AtomicBool = AtomicBool::new(false);
/// A press on the Dock was reported and the tick has not answered it yet. The press is the user's
/// own switch, so no peek may start between it and the activation it causes.
static PEEK_PRESSED: AtomicBool = AtomicBool::new(false);
/// The peek's own generation. A worker result from an older value belongs to a peek that has since
/// been restored, replaced or forgotten.
static PEEK_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Whether any Dock click interaction needs the active evidence tap, mirrored so the tap owner does
/// not read the config lock. The name is narrower than the meaning for historical reasons.
static CLICK_INTERACTIONS_ENABLED: AtomicBool = AtomicBool::new(false);
/// The frontmost-click action: 0 = off, 1 = hide, 2 = minimize. Mirrored for the input path.
static FRONTMOST_CLICK_ACTION: AtomicU8 = AtomicU8::new(0);
static RESTORE_MINIMIZED_CLICK_ENABLED: AtomicBool = AtomicBool::new(false);
static LEFT_CLICK_ACTIONS_ENABLED: AtomicBool = AtomicBool::new(false);
static QUICK_QUIT_ENABLED: AtomicBool = AtomicBool::new(false);
/// Bumped by every Dock press and by every mode/session invalidation. A click worker may commit only
/// while no newer press has arrived: rapid clicks make the newest press the user's choice.
static CLICK_INPUT_GENERATION: AtomicU64 = AtomicU64::new(0);
/// Incremented whenever any Dock-click setting changes, including an active-tap -> active-tap
/// transition that does not rebuild the watcher. Down evidence carries this value so it cannot be
/// completed under a different action setting.
static CLICK_SETTINGS_GENERATION: AtomicU64 = AtomicU64::new(0);
type ClickCandidateResult = (u64, dock_click::DockClickCandidate);
static CLICK_CANDIDATES: LazyLock<Mutex<Vec<ClickCandidateResult>>> =
    LazyLock::new(|| Mutex::new(Vec::new()));
/// Serializes settings invalidation with the one input commit that can suppress a native event.
/// The lock is held only around atomics and queue mutation, never around AX/AppKit work.
static CLICK_COMMIT_LOCK: Mutex<()> = Mutex::new(());

fn frontmost_click_value(value: &str) -> u8 {
    match value {
        "hide" => 1,
        "minimize" => 2,
        _ => 0,
    }
}

fn left_click_actions_enabled(
    feature_enabled: bool,
    frontmost_action: &str,
    restore_minimized: bool,
) -> bool {
    feature_enabled && (frontmost_click_value(frontmost_action) != 0 || restore_minimized)
}

fn click_interactions_enabled(
    feature_enabled: bool,
    frontmost_action: &str,
    restore_minimized: bool,
    quick_quit: bool,
) -> bool {
    feature_enabled
        && (left_click_actions_enabled(feature_enabled, frontmost_action, restore_minimized)
            || quick_quit)
}

pub(crate) fn left_click_actions_enabled_now() -> bool {
    LEFT_CLICK_ACTIONS_ENABLED.load(Ordering::Acquire)
}

pub(crate) fn quick_quit_enabled() -> bool {
    QUICK_QUIT_ENABLED.load(Ordering::Acquire)
}

/// Whether a callback installed for `session` still belongs to the live feature instance. An old
/// tap can survive for a few run-loop slices after `stop()`; it must fall back to pass-through in
/// that interval rather than swallowing a right-click whose quit commit validation would reject.
pub(crate) fn click_session_active(session: u64) -> bool {
    is_enabled() && SESSION.load(Ordering::Acquire) == session
}

pub(crate) fn dock_click_settings_generation() -> u64 {
    CLICK_SETTINGS_GENERATION.load(Ordering::Acquire)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClickActionPlan {
    None,
    RestoreMinimized,
    HideFrontmost,
    MinimizeFrontmost,
}

/// The one precedence rule of Dock click actions: restoration is the click's first job whenever the
/// target still has minimized windows; only a click with nothing to restore may hide or minimize the
/// already-frontmost app.
fn window_state_scan_needed(restore_enabled: bool, frontmost_action: u8) -> bool {
    restore_enabled || frontmost_action == 2
}

fn ax_window_scan_complete(scan: Option<&crate::window_collector::AxWindowStateScan>) -> bool {
    scan.is_some_and(|scan| {
        !scan.discovery_incomplete
            && !scan
                .windows
                .iter()
                .any(|(_, _, _, read_failed, discovery_incomplete)| {
                    *read_failed || *discovery_incomplete
                })
    })
}

/// AX implementations can throw Objective-C exceptions. On a click worker that must degrade to
/// "evidence unavailable" rather than taking down the whole process; the ordinary collector uses
/// the same boundary around its enumeration entry point.
fn catch_click_ax<T: Default>(label: &str, pid: i32, work: impl FnOnce() -> T) -> T {
    match objc2::exception::catch(std::panic::AssertUnwindSafe(work)) {
        Ok(value) => value,
        Err(exception) => {
            log_info!(
                "[dock-preview] click AX {} exception: pid={} {:?}",
                label,
                pid,
                exception
            );
            T::default()
        }
    }
}

fn click_action_plan(
    was_frontmost: bool,
    frontmost_action: u8,
    restore_enabled: bool,
    minimized_count: Option<usize>,
) -> ClickActionPlan {
    if restore_enabled {
        match minimized_count {
            Some(count) if count > 0 => return ClickActionPlan::RestoreMinimized,
            // Unknown is not "nothing to restore". A failed AX enumeration must not turn the same
            // click into hiding/minimizing the very windows the user asked to restore first.
            None => return ClickActionPlan::None,
            _ => {}
        }
    }
    if !was_frontmost {
        return ClickActionPlan::None;
    }
    match frontmost_action {
        1 => ClickActionPlan::HideFrontmost,
        2 => ClickActionPlan::MinimizeFrontmost,
        _ => ClickActionPlan::None,
    }
}

/// The external application that sat below the settings window when a settings-origin peek began.
/// The peeked application is only a transient activation: restoring the settings window must not
/// leave it ahead of the application the user had been using before opening settings.
#[derive(Clone, Copy, Debug)]
struct Underlay {
    pid: i32,
    /// The exact window that sat below settings. Re-fronting it is also what repairs the visual
    /// stack, not only the app activation order.
    wid: u32,
    /// PID reuse guard captured with the pid. A replacement process is never activated on the
    /// strength of a window ordering its predecessor owned.
    process_start_time_us: u64,
}

/// The front a peek took the window from.
#[derive(Clone, Debug)]
struct Origin {
    pid: i32,
    /// The front application's focused window, so a restore puts back the window the user was
    /// actually looking at rather than whichever one ends up first.
    focused_window: Option<u32>,
    /// Only a settings-window origin carries this: settings itself is the front being restored,
    /// while this is the external application that must sit underneath it again.
    underlay: Option<Underlay>,
}

/// The activation-order repair owed before a settings restore, if the captured process is still the
/// same instance. A peeked application never needs to be put underneath itself, and an external
/// origin already IS the application whose order the restore reinstates.
fn underlay_activation_target(
    origin: i32,
    own_pid: i32,
    peeked: PeekTarget,
    underlay: Option<Underlay>,
    current_start_time_us: Option<u64>,
) -> Option<(i32, u32)> {
    if origin != own_pid {
        return None;
    }
    let underlay = underlay?;
    if (underlay.pid, underlay.wid) == (peeked.pid, peeked.wid)
        || current_start_time_us != Some(underlay.process_start_time_us)
    {
        return None;
    }
    Some((underlay.pid, underlay.wid))
}

/// Whether the settings window captured as a first peek's origin is still the exact key window.
/// PID equality cannot answer this: the switcher can own key focus while the same process remains
/// frontmost. Retargets are exempt because their expected front is the already-peeked application,
/// not settings.
fn settings_origin_still_key(
    retarget: bool,
    origin_pid: i32,
    own_pid: i32,
    origin_window: Option<u32>,
    current_settings_key_window: Option<u32>,
) -> bool {
    retarget
        || origin_pid != own_pid
        || matches!(origin_window, Some(wid) if current_settings_key_window == Some(wid))
}

#[derive(Clone, Copy)]
struct DockPress {
    session: u64,
    at: Instant,
    point: (f64, f64),
}

#[derive(Clone, Copy)]
struct TileHit {
    tile: Rect,
    edge: DockEdge,
    lane: Rect,
    screen: Option<Rect>,
}

impl TileHit {
    fn contains(self, point: (f64, f64)) -> bool {
        self.lane.contains(point)
    }

    fn consistent_with(self, dock: DockState) -> bool {
        self.screen == dock.screen && dock.edge == Some(self.edge)
    }

    fn contains_current(self, point: (f64, f64), dock: DockState) -> bool {
        self.consistent_with(dock) && self.contains(point)
    }
}

#[derive(Clone)]
struct PendingOpen {
    at: Instant,
    pid: i32,
    bundle: String,
    hit: TileHit,
    request: u64,
    /// Whether the first interruption was logged. The state itself must restart the hover timer
    /// every time; this only keeps the diagnostic from repeating on every tick.
    deferred: bool,
}

#[derive(Clone)]
struct CurrentApp {
    pid: i32,
    identity_key: String,
    process_start_time_us: Option<u64>,
    hit: TileHit,
    request: u64,
}

#[derive(Clone)]
struct CollectContext {
    request: u64,
    bundle: String,
    hit: TileHit,
    visible: Rect,
    /// A development open (`--show-dock-preview`) has no real hover to revalidate against.
    dev: bool,
    pid: i32,
}

#[derive(Clone, Copy, Default)]
struct DockState {
    list: Option<Rect>,
    /// When `list` was pushed by the observer. A boundary observed before a press says nothing
    /// about where the pointer is after it (an auto-hidden Dock reveals in the meantime).
    list_at: Option<Instant>,
    screen: Option<Rect>,
    edge: Option<DockEdge>,
    revealed: bool,
}

/// Whether the feature is on. The settings switch is the only writer.
pub(crate) fn is_enabled() -> bool {
    ENABLED.load(Ordering::Acquire)
}

/// Start the observer, the tick and (through the tick) the panel.
pub(crate) fn start() {
    if ENABLED.swap(true, Ordering::AcqRel) {
        return;
    }
    // Seeded from the stored switch, the same way the observer's on/off state is: a live change goes
    // through `apply_peek_config_change`, and a start after a stop must not lose the stored value.
    PEEK_ENABLED.store(
        crate::config::CONFIG
            .read()
            .map(|config| config.dock_preview.peek_on_hover)
            .unwrap_or(false),
        Ordering::Release,
    );
    if let Ok(config) = crate::config::CONFIG.read() {
        store_dock_click_config(
            config.dock_preview.enabled,
            &config.dock_preview.frontmost_icon_click_action,
            config.dock_preview.restore_minimized_on_icon_click,
            config.dock_preview.cmd_right_click_quit,
        );
    }
    let session = SESSION.fetch_add(1, Ordering::AcqRel) + 1;
    crate::assert_main_thread("dock_preview::start");
    *DISMISSED_TILE.lock().unwrap() = None;
    DOCK_CLICK_PENDING.store(0, Ordering::Release);
    *DOCK_PRESS.lock().unwrap() = None;
    let sink: observer::EventSink = Arc::new(|event| {
        EVENTS.lock().unwrap().push(event);
        post_event_to_main();
    });
    let mut slot = OBSERVER.lock().unwrap();
    if slot.is_none() {
        *slot = observer::spawn(sink);
    }
    let Some(handle) = slot.as_ref() else {
        drop(slot);
        ENABLED.store(false, Ordering::Release);
        log_info!("Dock preview: observer thread could not start");
        return;
    };
    // A parked thread from the previous on period is reused, so a fast off/on cannot overlap two
    // subscriptions.
    handle.rebuild(session);
    drop(slot);
    start_tick_timer();
    start_dock_click_watcher();
    log_info!("Dock preview: observer started");
}

/// Stop the observer, hide the panel and cancel every pending decision.
pub(crate) fn stop() {
    if !ENABLED.swap(false, Ordering::AcqRel) {
        return;
    }
    crate::assert_main_thread("dock_preview::stop");
    {
        // Stopping the feature is the same kind of commit as changing click settings: a quick-quit
        // callback must either commit while the old session is wholly alive or fail validation and
        // leave the native click alone, never swallow for a session that is already being retired.
        let _commit = CLICK_COMMIT_LOCK.lock().unwrap();
        SESSION.fetch_add(1, Ordering::AcqRel);
        CLICK_INPUT_GENERATION.fetch_add(1, Ordering::AcqRel);
        CLICK_CANDIDATES.lock().unwrap().clear();
    }
    REQUEST.fetch_add(1, Ordering::AcqRel);
    PENDING_OPEN.lock().unwrap().take();
    *CLOSE_PHASE.lock().unwrap() = None;
    *CURRENT_APP.lock().unwrap() = None;
    stop_dock_reveal_keeper();
    stop_dock_click_watcher();
    DOCK_CLICK_PENDING.store(0, Ordering::Release);
    *DISMISSED_TILE.lock().unwrap() = None;
    *DOCK_PRESS.lock().unwrap() = None;
    // The peek is torn down through the same path as a hidden panel. `stop()` used to call
    // `panel::hide()` directly, which left a peeked window in front after the feature was turned
    // off, and left a raise prepared by a worker able to commit after the feature was gone. The
    // session reset afterwards drops the model (a hold included) instead of carrying it into the
    // next start.
    // The teardown makes EXACTLY ONE synchronous Accessibility attempt, however many restores are
    // waiting (one peek's, plus whatever a click parked). Each attempt can wait out the AX timeout, and
    // this runs inside the settings callback. So the requests are collected first, handed to the
    // queue once, and drained once; everything that survives goes to the timer below.
    collect_peek_then_park_restores();
    peek_session_reset();
    // The one synchronous pass. It re-queues whatever could not be read yet, and the schedule below
    // takes over from there.
    drain_peek_restores();
    PEEK_PRESSED.store(false, Ordering::Release);
    panel::hide();
    panel::flush_records();
    crate::thumbnail::begin_dock_capture_epoch();
    stop_tick_timer();
    if let Some(handle) = OBSERVER.lock().unwrap().as_ref() {
        handle.pause();
    }
    EVENTS.lock().unwrap().clear();
    RESULTS.lock().unwrap().clear();
    // A worker that was still validating when the feature stopped would otherwise match a
    // `raising` value and activate a window after the feature went away. The generation is what a
    // queued result is checked against, so bumping it retires every one of them.
    PEEK_GENERATION.fetch_add(1, Ordering::AcqRel);
    PEEK_RAISES_READY.lock().unwrap().clear();
    // The single schedule for this teardown: after `stop()` there is no tick left to retry a restore,
    // and the activation notification that would otherwise wake one returns early once the feature is
    // off. Called once -- two calls could see the same non-empty queue and start two workers that
    // would each hammer the same request.
    schedule_peek_restore_settle();
    log_info!("Dock preview: stopped");
}

/// The settings switch changed (or a reload restored it).
pub(crate) fn apply_config_change(enabled: bool) {
    if enabled == is_enabled() {
        return;
    }
    if enabled {
        start();
    } else {
        stop();
    }
}

/// The app quit or the screens changed: anything on screen no longer describes the moment.
/// Every application activation the system reports reaches the peek too.
///
/// An application activation cannot prove which window of that application arrived, so exact
/// delivery is left to the raise generation's focus evidence. This notification still wakes queued
/// restore checks, and an activation outside the peek/origin pair is someone else's switch: the
/// peek must stand aside rather than fight it. This covers the switcher's own Command+Tab and a
/// Dock click, which both go through the same notification.
pub(crate) fn handle_app_activation(pid: i32) {
    if !is_enabled() {
        return;
    }
    // A restore that could not read the front is retried here first: this notification is exactly
    // the moment the front becomes readable, and it can arrive after the peek's own tick is gone.
    if is_main_thread() {
        drain_peek_restores();
    }
    let Ok(slot) = PEEK.lock() else {
        return;
    };
    // A raise is still being prepared: the peek is not up yet, but the pointer may already have
    // been abandoned, so the prepared switch is retired and the card held until the pointer leaves.
    if slot.raising.is_some() && slot.model.peeked().is_none() {
        // The card cannot come from the model here: issuing the raise disarmed it. The card under
        // the pointer is the one the raise was for as long as the pointer has not moved.
        drop(slot);
        hold_peek_card(ClearReason::UserSwitched);
        PEEK_GENERATION.fetch_add(1, Ordering::AcqRel);
        return;
    }
    // Nothing is up. An activation that arrives while a card is only ARMED is the user choosing
    // somewhere else before the dwell ran out: the timer must be cancelled here, or it would fire a
    // few milliseconds later and take the front back from the application they just picked. The
    // peeked case below is the same idea for a peek that is already up.
    let Some(target) = slot.model.peeked() else {
        if slot.model.armed().is_some() || slot.model.held().is_some() {
            drop(slot);
            hold_peek_card(ClearReason::UserSwitched);
        }
        return;
    };
    let expected = target.pid == pid || slot.origin.as_ref().map(|origin| origin.pid) == Some(pid);
    drop(slot);
    if expected {
        return;
    }
    hold_peek_card(ClearReason::UserSwitched);
}

pub(crate) fn handle_app_terminated(pid: i32) {
    if !is_enabled() {
        return;
    }
    // Either end of a peek can quit: the peeked application loses the show, the origin loses the
    // application the front is owed back to.
    handle_peek_app_terminated(pid);
    let current = CURRENT_APP.lock().unwrap().as_ref().map(|app| app.pid);
    if current == Some(pid) {
        hide_panel();
    }
    let cancel = {
        let pending = PENDING_OPEN.lock().unwrap();
        pending.as_ref().map(|open| open.pid) == Some(pid)
    };
    if cancel {
        PENDING_OPEN.lock().unwrap().take();
    }
}

/// Drop an open panel because its layout settings changed (the row/list threshold). The observer
/// keeps running: the next hover opens the panel again with the new layout.
pub(crate) fn hide_for_layout_change() {
    if panel::is_visible() {
        hide_panel();
        panel::flush_records();
    }
}

/// Drop every piece of preview state because the admission policy changed. Unlike a layout change,
/// an in-flight collection cannot be allowed to finish under the pre-edit policy and then open just
/// after the edit: `hide_panel` advances the request epoch even when no panel has appeared yet.
pub(crate) fn hide_for_policy_change() {
    hide_panel();
}

pub(crate) fn handle_screen_params_changed() {
    if is_enabled() {
        hide_panel();
    }
}

/// The configured threshold: the most windows a single row shows before the panel becomes a list.
pub(crate) fn cards_per_row() -> usize {
    crate::config::CONFIG
        .read()
        .map(|config| config.dock_preview.cards_per_row as usize)
        .unwrap_or(crate::config::DOCK_CARDS_PER_ROW_DEFAULT as usize)
}

/// Whether the user asked for the list presentation regardless of what the count would allow.
pub(crate) fn list_mode() -> bool {
    crate::config::CONFIG
        .read()
        .map(|config| config.dock_preview.list_mode)
        .unwrap_or(false)
}

/// The app the open panel belongs to, with the identity and request its targets are checked against.
fn current_identity() -> Option<(i32, String, Option<u64>)> {
    let app = CURRENT_APP.lock().unwrap().clone()?;
    Some((app.pid, app.identity_key, app.process_start_time_us))
}

/// A row's body was clicked: activate its window, then leave. Identity and window presence are
/// verified on a worker: both need Accessibility for some windows, and the main thread must not
/// block on a target that does not answer.
///
/// Material, glass style, theme and palette are baked into the cached panel when it is built, and
/// the panel is reused across hovers. A visual refresh drops the cache; the next open rebuilds with
/// the current surface. Unlike the other floating panels the preview is transient, so retiring the
/// cache is its form of the live material swap.
pub(crate) fn drop_cached_panel() {
    // A VISIBLE preview goes through the full close flow first, not a bare destroy: the reveal
    // keeper, the preview's identity and the capture tickets all retire with it -- otherwise an
    // auto-hidden Dock can stay held on screen after its preview is gone. An invisible one must
    // not: the close flow would also cancel a pending open whose collection is still in flight,
    // and the observer dedupes the unchanged hover signature, so a pointer resting on the same
    // tile would never see the preview it already waited for. That open is safe to keep: when its
    // result lands, `panel::show` builds the shell from the current surface facts (and the reuse
    // check would refuse a stale one anyway).
    if panel::is_visible() {
        hide_panel();
    }
    panel::drop_cached_panel();
}

/// The target is the one resolved under the panel lock (`panel::hit_target`), never an index: a
/// scroll or a removal between the click and this call would otherwise pick another row.
pub(crate) fn activate_target(target: panel::HitTarget) {
    let Some((app_pid, identity_key, start_time_us)) = current_identity() else {
        hide_panel();
        return;
    };
    if target.pid != app_pid {
        hide_panel();
        return;
    }
    let Some(window) = panel::item_window(target.pid, target.wid) else {
        return;
    };
    // Every check the main thread can make has passed, so the click is one this panel can carry
    // out. Only now does the peek get paused: an earlier pause would be suspended by a return that
    // never started a worker.
    //
    // The click is an explicit choice, so it PAUSES the peek instead of letting the panel's own
    // teardown restore first: the front must not stop at the origin on its way to the window the
    // user picked. Paused rather than forgotten, because the validation below can still fail -- and
    // a failed click must give the peek back, or a window it raised would stay in front with no
    // restore left to answer for it. A newer click supersedes an older paused one.
    let intent = next_click_intent();
    park_paused_for(intent, pause_peek_for_click());
    let (pid, wid) = (target.pid, target.wid);
    let (minimized, other_desktop) = (window.minimized, window.other_desktop);
    let identity = (app_pid, identity_key, start_time_us);
    let request = target.request;
    let spawn = std::thread::Builder::new()
        .name("com.eacryo.oh-my-tab.dock-preview-activate".to_string())
        .spawn(move || {
            let identity_ok = windows::process_identity_matches(identity.0, &identity.1, identity.2);
            let presence = windows::window_presence(pid, wid);
            let ok = identity_ok && presence == decisions::WindowPresence::Present;
            log_debug!(
                "[dock-preview] activation check pid={pid} wid={wid} identity={identity_ok} presence={presence:?}"
            );
            ACTIVATE_RESULTS.lock().unwrap().push((
                request,
                intent,
                pid,
                wid,
                ok,
                minimized,
                other_desktop,
            ));
            post_event_to_main();
        });
    if spawn.is_err() {
        // No worker means no validation, and therefore no click: put the paused restore back
        // instead of leaving the window the peek raised in front for good.
        log_debug!(
            "[dock-preview] activation worker could not start; the peek restore is restored"
        );
        requeue_paused_restores(unpark_restores(intent));
        hide_panel();
    }
}

fn drain_activate_results() {
    let results = {
        let mut queue = ACTIVATE_RESULTS.lock().unwrap();
        std::mem::take(&mut *queue)
    };
    for (request, intent, pid, wid, ok, minimized, other_desktop) in results {
        // A click belongs to the PANEL's content generation alone: `hit_target` resolved the row
        // under the panel lock, so the generation names exactly the content the user saw. The
        // global hover epoch is deliberately NOT part of this check -- brushing a neighbour tile
        // allocates one while this panel intentionally stays on screen (and the cancelled open
        // never produces anything, yet the bump is irreversible), so counting it invalidated every
        // click that crossed another icon on its way up to the cards. A hide zeroes the panel's
        // generation and a replacement shows under a fresh one, so the panel generation alone
        // retires every click whose panel is really gone. Close results already commit by this
        // same rule (`smoke_close_results_follow_panel_generation`).
        let panel_request = panel::current_request();
        if panel_request != Some(request) {
            log_debug!(
                "[dock-preview] click intent {intent} pid={pid} wid={wid} rejected: the panel generation moved on (click request {request}, panel {panel_request:?})"
            );
            // The hover or panel this click belonged to is gone: the parked restore comes back
            // (unless a later click already decided the front), so a window the peek raised cannot
            // be left in front with nobody to answer for it.
            requeue_paused_restores(unpark_restores(intent));
            continue;
        }
        if intent != CLICK_INTENT.load(Ordering::Acquire) {
            // Two clicks on the same panel share the hover request, so `request` alone cannot tell
            // them apart. Only the NEWEST click may decide: the user's last click is their choice,
            // and a slower earlier validation coming back first must not take it away. The parked
            // restore stays parked (the newer click owns it) until that click reports.
            log_debug!(
                "[dock-preview] click intent {intent} superseded by {}; not activating",
                CLICK_INTENT.load(Ordering::Acquire)
            );
            crate::e2e_state::record("dock_preview_click_superseded");
            continue;
        }
        if !ok {
            log_debug!("[dock-preview] activation target not confirmed; not raising");
            // The user's click did not land, so nothing supersedes the peek's own restore: put the
            // parked request back and let it apply under the usual ownership rules.
            requeue_paused_restores(unpark_restores(intent));
            continue;
        }
        if !panel::item_activatable(request, pid, wid) {
            // The generation still matches, but the row itself is gone or mid-close: the window is
            // already leaving, so activating it cannot be what the user wants. The click did not
            // land, and the parked restore goes back under the usual rules.
            log_debug!(
                "[dock-preview] activation target pid={pid} wid={wid} is gone or mid-close at commit; not raising"
            );
            requeue_paused_restores(unpark_restores(intent));
            continue;
        }
        // The validation confirmed this click, and it is the newest one. Retire every restore parked
        // by an older click whose validation may still be in flight: the committed intent is what
        // stops that late result from undoing this switch.
        CLICK_COMMITTED.store(intent, Ordering::Release);
        supersede_pending_restores("an explicit card click");
        hide_panel();
        crate::overlay::activate_and_raise(pid, wid, minimized, other_desktop);
    }
}

/// A row's close button was clicked: ask the system to close that window. As in the switcher, an
/// accepted AX close removes the row immediately; only a refused close restores it.
pub(crate) fn close_target(target: panel::HitTarget) {
    let Some((app_pid, identity_key, start_time_us)) = current_identity() else {
        return;
    };
    if target.pid != app_pid {
        return;
    }
    let (pid, wid) = (target.pid, target.wid);
    // The row stops taking clicks now; a second press on the same generation is refused here.
    if !panel::begin_close_pending(pid, wid) {
        return;
    }
    panel::flush_records();
    let identity = (app_pid, identity_key.clone(), start_time_us);
    let request = target.request;
    // Captured here, where the close starts: the panel may hide (and advance its request
    // generation) while the close is still being confirmed, and that must not cancel the quit.
    let quit_target = crate::window_collector::last_window::target_for_dock_close(
        pid,
        wid,
        identity_key,
        start_time_us,
    );
    let spawn = std::thread::Builder::new()
        .name("com.eacryo.oh-my-tab.dock-preview-close".to_string())
        .spawn(move || {
            let verified = windows::process_identity_matches(identity.0, &identity.1, identity.2)
                && windows::window_presence(pid, wid) == decisions::WindowPresence::Present;
            // The whole close runs through the shared transaction: the enabled switch's pre-check
            // happens before the close, the outcome is published to the panel right after it, and
            // the evidence work that may request a quit stays independent of the panel's own
            // request generation (the panel can hide while this is still being confirmed).
            crate::window_collector::last_window::close_and_maybe_quit(
                quit_target,
                || verified && crate::window_collector::close_ax_window(pid, wid),
                |accepted| {
                    CLOSE_RESULTS.lock().unwrap().push(CloseOutcome {
                        request,
                        pid,
                        wid,
                        accepted,
                    });
                    post_event_to_main();
                },
            );
        });
    if spawn.is_err() {
        // No worker means no AX call: give the row back instead of leaving it stuck pending.
        panel::cancel_close_if_pending(request, pid, wid);
        panel::flush_records();
    }
}

fn drain_close_results() {
    let results: Vec<CloseOutcome> = {
        let mut queue = CLOSE_RESULTS.lock().unwrap();
        std::mem::take(&mut *queue)
    };
    for outcome in results {
        if outcome.accepted {
            match panel::commit_close_if_pending(outcome.request, outcome.pid, outcome.wid) {
                Some(panel::ContentFit::Placed) => {}
                Some(panel::ContentFit::Resized(size, scroll)) => {
                    if !panel::apply_resize(size, scroll) {
                        hide_panel_after_close_commit();
                    }
                }
                Some(panel::ContentFit::Gone) => hide_panel_after_close_commit(),
                // A replacement panel owns this epoch now, or the item was never/ no longer pending.
                None => continue,
            }
        } else if panel::cancel_close_if_pending(outcome.request, outcome.pid, outcome.wid) {
            log_debug!("[dock-preview] AX close refused; returning the card to normal");
        }
        panel::flush_records();
    }
}

/// Start (or re-point) the Dock reveal keeper for an open panel.
fn start_dock_reveal_keeper(anchor: Rect, edge: DockEdge) {
    if !reveal::dock_auto_hide_enabled() {
        return;
    }
    let Some(screen) = DOCK_STATE.lock().unwrap().screen else {
        return;
    };
    let Some(pid) = running_pid_for_bundle("com.apple.dock") else {
        return;
    };
    let point = reveal::reveal_point(edge, anchor, screen);
    let mut slot = DOCK_REVEAL.lock().unwrap();
    if slot.is_none() {
        *slot = Some(reveal::spawn());
    }
    if let Some(handle) = slot.as_ref() {
        handle.start(pid, point);
    }
}

/// Follow the Dock icon when it moves under magnification while the panel is open.
fn update_dock_reveal_keeper(anchor: Rect, edge: DockEdge) {
    let Some(screen) = DOCK_STATE.lock().unwrap().screen else {
        return;
    };
    let point = reveal::reveal_point(edge, anchor, screen);
    if let Some(handle) = DOCK_REVEAL.lock().unwrap().as_ref() {
        handle.update(point);
    }
}

/// Release the Dock so it can hide again once the panel is gone. A pointer that is back on the
/// Dock keeps it visible by itself, so no farewell event is posted in that case.
fn stop_dock_reveal_keeper() {
    let dock = *DOCK_STATE.lock().unwrap();
    let pointer_on_dock = pointer_in_cg().is_some_and(|pointer| dock_hit_contains(dock, pointer));
    if let Some(handle) = DOCK_REVEAL.lock().unwrap().as_ref() {
        handle.stop(!pointer_on_dock);
    }
}

fn other_panel_visible() -> bool {
    crate::overlay::panel_is_visible_for_e2e() || crate::clipboard::picker_is_visible()
}

// ---------------------------------------------------------------------------------------------
// Press on the Dock
// ---------------------------------------------------------------------------------------------

/// Start (or re-point) the Dock press watcher. Called when the feature starts and from the hover
/// path: a press often lands inside the open delay, before any panel exists, and the watcher has to
/// be listening by then. Re-pointing covers a Dock that restarted since the last call.
fn start_dock_click_watcher() {
    let session = SESSION.load(Ordering::Acquire);
    if session == 0 {
        return;
    }
    let Some(pid) = running_pid_for_bundle("com.apple.dock") else {
        return;
    };
    let mut slot = DOCK_CLICK.lock().unwrap();
    if slot.is_none() {
        *slot = Some(dock_click::spawn());
    }
    if let Some(handle) = slot.as_ref() {
        handle.start(
            pid,
            session,
            CLICK_INTERACTIONS_ENABLED.load(Ordering::Acquire),
        );
    }
}

fn stop_dock_click_watcher() {
    if let Some(handle) = DOCK_CLICK.lock().unwrap().as_ref() {
        handle.stop();
    }
}

/// A press landed on the Dock at `point`, reported by the tap installed for `session`. Called on the
/// watcher thread: record the fact and wake the main thread, which owns the panel.
pub(crate) fn note_dock_click(point: (f64, f64), session: u64) {
    if session == 0 || !click_session_active(session) {
        return;
    }
    CLICK_INPUT_GENERATION.fetch_add(1, Ordering::AcqRel);
    *DOCK_PRESS.lock().unwrap() = Some(DockPress {
        session,
        at: Instant::now(),
        point,
    });
    // A later press replaces the pending one: only the newest press describes the pointer, and the
    // main thread judges its session when it runs.
    DOCK_CLICK_PENDING.store(session, Ordering::Release);
    post_event_to_main();
}

fn store_dock_click_config(
    feature_enabled: bool,
    frontmost_action: &str,
    restore_minimized: bool,
    quick_quit: bool,
) {
    FRONTMOST_CLICK_ACTION.store(frontmost_click_value(frontmost_action), Ordering::Release);
    RESTORE_MINIMIZED_CLICK_ENABLED.store(restore_minimized, Ordering::Release);
    LEFT_CLICK_ACTIONS_ENABLED.store(
        left_click_actions_enabled(feature_enabled, frontmost_action, restore_minimized),
        Ordering::Release,
    );
    QUICK_QUIT_ENABLED.store(quick_quit, Ordering::Release);
    CLICK_INTERACTIONS_ENABLED.store(
        click_interactions_enabled(
            feature_enabled,
            frontmost_action,
            restore_minimized,
            quick_quit,
        ),
        Ordering::Release,
    );
}

/// A click candidate whose pre-click evidence was gathered by the active pass-through tap.
/// Called on the watcher thread; the main thread owns the decision and the delayed worker.
fn commit_click_candidate(candidate: dock_click::DockClickCandidate) -> bool {
    // Validation, invalidation and enqueue are one commit. Without this lock a settings update can
    // increment its generation after validation but before enqueue, leaving a candidate tagged with
    // the old settings in the new configuration's queue.
    let _commit = CLICK_COMMIT_LOCK.lock().unwrap();
    if candidate.session == 0
        || !CLICK_INTERACTIONS_ENABLED.load(Ordering::Acquire)
        || candidate.settings_generation != CLICK_SETTINGS_GENERATION.load(Ordering::Acquire)
    {
        return false;
    }
    let generation = CLICK_INPUT_GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
    let mut queue = CLICK_CANDIDATES.lock().unwrap();
    // An ordinary click commits at most once. If several mouse-ups are reported before the main
    // thread drains them, the newest press is the user's choice and replaces an older candidate.
    queue.retain(|(_, old)| old.pid != candidate.pid || old.session != candidate.session);
    queue.push((generation, candidate));
    true
}

pub(crate) fn note_dock_click_candidate(candidate: dock_click::DockClickCandidate) {
    if commit_click_candidate(candidate) {
        post_event_to_main();
    }
}

/// The click settings changed. Their combined value is part of the tap installation identity, so
/// re-pointing the watcher rebuilds passive<->active mode; pending gestures and actions never cross
/// that edge.
pub(crate) fn apply_dock_click_config_change(
    feature_enabled: bool,
    frontmost_action: &str,
    restore_minimized: bool,
    quick_quit: bool,
) {
    {
        let _commit = CLICK_COMMIT_LOCK.lock().unwrap();
        CLICK_SETTINGS_GENERATION.fetch_add(1, Ordering::AcqRel);
        store_dock_click_config(
            feature_enabled,
            frontmost_action,
            restore_minimized,
            quick_quit,
        );
        CLICK_INPUT_GENERATION.fetch_add(1, Ordering::AcqRel);
        CLICK_CANDIDATES.lock().unwrap().clear();
    }
    if is_enabled() {
        start_dock_click_watcher();
    }
}

fn quick_quit_commit_within_deadline(now_uptime_ns: u64, deadline_uptime_ns: u64) -> bool {
    now_uptime_ns <= deadline_uptime_ns
}

/// A verified quick-quit gesture reported by the active tap. Called on the watcher thread.
///
/// Acceptance is a real commit because the active tap suppresses the Dock's menu on the strength of
/// it. Once committed, the quit belongs to the execution worker: later ordinary Dock presses, click
/// setting edits or feature retirement must not leave the interaction with neither menu nor quit.
pub(crate) fn note_dock_quick_quit_candidate(
    candidate: dock_click::QuickQuitCandidate,
    commit_deadline_uptime_ns: u64,
) -> bool {
    let accepted = {
        let _commit = CLICK_COMMIT_LOCK.lock().unwrap();
        candidate.session != 0
            && quick_quit_enabled()
            && click_session_active(candidate.session)
            && candidate.settings_generation == CLICK_SETTINGS_GENERATION.load(Ordering::Acquire)
            && quick_quit_commit_within_deadline(
                crate::event_tap::uptime_ns(),
                commit_deadline_uptime_ns,
            )
    };
    accepted && spawn_quick_quit_worker(candidate)
}

fn spawn_quick_quit_worker(candidate: dock_click::QuickQuitCandidate) -> bool {
    std::thread::Builder::new()
        .name("com.eacryo.oh-my-tab.dock-quick-quit".to_string())
        .spawn(move || {
            // The gesture was committed before its native menu was suppressed. There is deliberately
            // no later feature/input-generation cancellation here; the verified terminate functions
            // still re-check the exact process incarnation immediately before delivering the request.
            let committed = || true;
            let accepted = if candidate.force {
                crate::window_collector::force_terminate_application_verified(
                    candidate.pid,
                    &candidate.identity_key,
                    candidate.process_start_time_us,
                    &committed,
                )
            } else {
                crate::window_collector::terminate_application_verified(
                    candidate.pid,
                    &candidate.identity_key,
                    candidate.process_start_time_us,
                    &committed,
                )
            };
            if accepted {
                log_info!(
                    "[dock-preview] {} application after Dock quick quit: pid={} bundle={}",
                    if candidate.force {
                        "force-terminated"
                    } else {
                        "terminated"
                    },
                    candidate.pid,
                    candidate.bundle
                );
                crate::e2e_state::record_from_worker(if candidate.force {
                    "dock_preview_quick_force_quit"
                } else {
                    "dock_preview_quick_quit"
                });
            }
        })
        .map(|_| true)
        .unwrap_or_else(|_| {
            log_debug!("[dock-preview] Dock quick-quit worker could not start");
            false
        })
}

fn peek_occupies_front_for_click_action() -> bool {
    let Ok(slot) = PEEK.lock() else {
        return true;
    };
    slot.raising.is_some() || slot.model.peeked().is_some() || slot.model.armed().is_some()
}

fn drain_click_candidates() {
    let candidates: Vec<ClickCandidateResult> = {
        let mut queue = CLICK_CANDIDATES.lock().unwrap();
        std::mem::take(&mut *queue)
    };
    for (generation, candidate) in candidates {
        if !is_enabled()
            || !CLICK_INTERACTIONS_ENABLED.load(Ordering::Acquire)
            || candidate.session != SESSION.load(Ordering::Acquire)
            || generation != CLICK_INPUT_GENERATION.load(Ordering::Acquire)
            || candidate.settings_generation != CLICK_SETTINGS_GENERATION.load(Ordering::Acquire)
            || peek_occupies_front_for_click_action()
        {
            continue;
        }
        let session = candidate.session;
        let spawn = std::thread::Builder::new()
            .name("com.eacryo.oh-my-tab.dock-click-action".to_string())
            .spawn(move || {
                // Native Dock behavior owns activation/unhide. Waiting one short turn lets the
                // pass-through click finish that work; acting earlier could be undone by the click.
                std::thread::sleep(Duration::from_millis(120));
                if generation != CLICK_INPUT_GENERATION.load(Ordering::Acquire)
                    || session != SESSION.load(Ordering::Acquire)
                    || !CLICK_INTERACTIONS_ENABLED.load(Ordering::Acquire)
                    || !ENABLED.load(Ordering::Acquire)
                {
                    return;
                }
                if !crate::app_identity::is_same_instance(
                    candidate.pid,
                    &candidate.identity_key,
                    candidate.process_start_time_us,
                ) {
                    return;
                }

                let restore_enabled = RESTORE_MINIMIZED_CLICK_ENABLED.load(Ordering::Acquire);
                let frontmost_action = FRONTMOST_CLICK_ACTION.load(Ordering::Acquire);
                // A pure hide needs no window-state scan at all: the pre-click anchor and process
                // identity are its evidence. Restore/minimize do need AX because it distinguishes a
                // minimized window from one merely living on another Space.
                let needs_window_states = window_state_scan_needed(restore_enabled, frontmost_action);
                let scan = if needs_window_states {
                    catch_click_ax("window scan", candidate.pid, || {
                        crate::window_collector::get_ax_windows_for_pid_fresh(candidate.pid)
                    })
                } else {
                    None
                };
                let windows = scan.as_ref().map(|scan| scan.windows.as_slice());
                let minimized: Vec<u32> = windows
                    .unwrap_or(&[])
                    .iter()
                    .filter(|(_, _, minimized, _, _)| *minimized)
                    .map(|(wid, _, _, _, _)| *wid)
                    .collect();

                let wait_for_front = || {
                    for attempt in 0..8 {
                        if generation != CLICK_INPUT_GENERATION.load(Ordering::Acquire) {
                            return false;
                        }
                        let frontmost = objc2::rc::autoreleasepool(|_| unsafe {
                            crate::app_identity::frontmost_pid()
                        });
                        if frontmost == Some(candidate.pid) {
                            return true;
                        }
                        if attempt == 7 {
                            return false;
                        }
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    false
                };

                // The AX enumeration above can outlive the click it describes. Revalidate the input
                // generation after it; otherwise a fast second Dock click could still receive the
                // first click's hide/minimize/restore batch.
                if generation != CLICK_INPUT_GENERATION.load(Ordering::Acquire) {
                    return;
                }
                let click_still_current = || {
                    generation == CLICK_INPUT_GENERATION.load(Ordering::Acquire)
                        && session == SESSION.load(Ordering::Acquire)
                        && CLICK_INTERACTIONS_ENABLED.load(Ordering::Acquire)
                        && ENABLED.load(Ordering::Acquire)
                };

                let window_scan_complete = ax_window_scan_complete(scan.as_ref());
                if frontmost_action == 2 && !window_scan_complete {
                    return;
                }
                let minimized_count = if window_scan_complete {
                    Some(minimized.len())
                } else {
                    None
                };
                let plan = click_action_plan(
                    candidate.was_frontmost,
                    frontmost_action,
                    restore_enabled,
                    minimized_count,
                );
                if plan == ClickActionPlan::RestoreMinimized {
                    if !wait_for_front()
                        || !crate::app_identity::is_same_instance(
                            candidate.pid,
                            &candidate.identity_key,
                            candidate.process_start_time_us,
                        )
                    {
                        return;
                    }
                    let mut restored = 0usize;
                    for wid in minimized {
                        if generation != CLICK_INPUT_GENERATION.load(Ordering::Acquire) {
                            return;
                        }
                        if catch_click_ax("restore write", candidate.pid, || {
                            crate::window_collector::set_ax_minimized_with_identity(
                                candidate.pid,
                                &candidate.identity_key,
                                candidate.process_start_time_us,
                                wid,
                                false,
                                &click_still_current,
                            )
                        }) {
                            restored += 1;
                        }
                    }
                    if restored > 0 {
                        log_info!(
                            "[dock-preview] restored minimized windows after Dock icon click: pid={} count={}",
                            candidate.pid,
                            restored
                        );
                        crate::e2e_state::record_from_worker("dock_preview_click_restore_minimized");
                    }
                    return;
                }

                match plan {
                    ClickActionPlan::HideFrontmost => {
                        // Hide keeps the old strict anchor rule: without a visible window there is
                        // nothing user-visible to hide, and the anchor is part of the evidence that
                        // this was really a frontmost-window click.
                        if candidate.anchor_window.is_none() || !wait_for_front() {
                            return;
                        }
                        let hidden = crate::window_collector::hide_application_verified(
                            candidate.pid,
                            &candidate.identity_key,
                            candidate.process_start_time_us,
                            &click_still_current,
                        );
                        if hidden {
                            log_info!(
                                "[dock-preview] hid frontmost app after Dock icon click: pid={} bundle={}",
                                candidate.pid,
                                candidate.bundle
                            );
                            crate::e2e_state::record_from_worker("dock_preview_click_hide");
                        }
                    }
                    ClickActionPlan::MinimizeFrontmost => {
                        if !wait_for_front()
                            || !crate::app_identity::is_same_instance(
                                candidate.pid,
                                &candidate.identity_key,
                                candidate.process_start_time_us,
                            )
                        {
                            return;
                        }
                        let visible: Vec<u32> = windows
                            .unwrap_or(&[])
                            .iter()
                            .filter(|(_, _, minimized, read_failed, _)| !*minimized && !*read_failed)
                            .map(|(wid, _, _, _, _)| *wid)
                            .collect();
                        let mut minimized_count = 0usize;
                        for wid in visible {
                            if generation != CLICK_INPUT_GENERATION.load(Ordering::Acquire) {
                                return;
                            }
                            if catch_click_ax("minimize write", candidate.pid, || {
                                crate::window_collector::set_ax_minimized_with_identity(
                                    candidate.pid,
                                    &candidate.identity_key,
                                    candidate.process_start_time_us,
                                    wid,
                                    true,
                                    &click_still_current,
                                )
                            }) {
                                minimized_count += 1;
                            }
                        }
                        if minimized_count > 0 {
                            log_info!(
                                "[dock-preview] minimized frontmost app windows after Dock icon click: pid={} count={}",
                                candidate.pid,
                                minimized_count
                            );
                            crate::e2e_state::record_from_worker("dock_preview_click_minimize");
                        }
                    }
                    _ => {}
                }
            });
        if spawn.is_err() {
            log_debug!("[dock-preview] Dock click action worker could not start");
        }
    }
}

/// A press on the Dock closes the preview on the press itself, the way the Windows taskbar closes
/// its thumbnail flyout; the switch the press starts is not waited for.
fn dismiss_for_dock_click(session: u64) {
    if session != SESSION.load(Ordering::Acquire) {
        log_debug!("[dock-preview] ignoring a press from a retired session");
        return;
    }
    // The press is the user's own switch, and the Dock is about to activate the pressed tile. A peek
    // that is up gives the front back at once, and no new peek may start until the tick has answered
    // this press -- otherwise the two activations would race and the restore could come second.
    PEEK_PRESSED.store(true, Ordering::Release);
    restore_peek();
    let pending_target = PENDING_OPEN
        .lock()
        .unwrap()
        .as_ref()
        .map(|open| (open.pid, open.hit));
    // A hover between its open delay and its panel has neither a panel nor a pending entry: its
    // collector is already running. That press must dismiss the preview too, or the panel would
    // appear just after the click that was meant to close it. A context left behind by a request
    // that is already invalid describes nothing.
    let collecting_target = {
        let context = COLLECT_CONTEXT.lock().unwrap();
        context
            .as_ref()
            .filter(|context| {
                decisions::event_is_current(context.request, REQUEST.load(Ordering::Acquire))
            })
            .map(|context| (context.pid, context.hit))
    };
    let visible = panel::is_visible();
    if !visible && pending_target.is_none() && collecting_target.is_none() {
        return;
    }
    // The panel's geometry survives a hide, so trust the hover's own record first: after a hide it
    // is the only thing that still describes this hover.
    let target = pending_target.or(collecting_target).or_else(|| {
        CURRENT_APP
            .lock()
            .unwrap()
            .as_ref()
            .map(|app| (app.pid, app.hit))
    });
    // The press stays for the pressed tile's own open. Pressing tile B while tile A's preview is
    // shown dismisses A here, and B's hover notification may arrive after this: the press point is
    // what keeps the preview from opening under the finger that is still pressing B. It is consumed
    // when it matches such an open, when a post-press notification shows the pointer on another
    // tile, and when the tick sees the pointer leave the Dock.
    if visible {
        // Before the hide, so the frame `dock_preview_hide` writes carries the new count: with no
        // later event the file would otherwise keep the old value forever, and a scenario reads it.
        PRESS_DISMISSALS.fetch_add(1, Ordering::AcqRel);
    }
    hide_panel();
    if let Some((pid, hit)) = target {
        *DISMISSED_TILE.lock().unwrap() = Some((pid, hit));
    }
    log_debug!("[dock-preview] Dock press dismissed the preview");
}

fn dock_hit_contains(dock: DockState, pointer: (f64, f64)) -> bool {
    match (dock.edge, dock.list, dock.screen) {
        (Some(edge), Some(list), Some(screen)) => {
            layout::open_dock_lane(edge, list, screen).contains(pointer)
        }
        (_, Some(list), _) => list.contains(pointer),
        _ => false,
    }
}

fn tile_hit(tile: Rect, edge: DockEdge) -> TileHit {
    let dock = *DOCK_STATE.lock().unwrap();
    let lane = match (dock.list, dock.screen) {
        (Some(list), Some(screen)) => layout::open_tile_lane(edge, tile, list, screen),
        _ => tile,
    };
    TileHit {
        tile,
        edge,
        lane,
        screen: dock.screen,
    }
}

fn current_dismissed_tile() -> Option<(i32, Rect)> {
    let dock = *DOCK_STATE.lock().unwrap();
    (*DISMISSED_TILE.lock().unwrap())
        .and_then(|(pid, hit)| hit.consistent_with(dock).then_some((pid, hit.lane)))
}

/// Apply one tick's pointer sample to the press/latch state. The tick is the only observer whose
/// sample describes where the pointer is *now*; a queued Dock notification describes an older
/// position, which is why nothing here is driven by notifications.
fn release_dismiss_state(pointer: (f64, f64)) {
    let dock = *DOCK_STATE.lock().unwrap();
    let mut latch = DISMISSED_TILE.lock().unwrap();
    let mut press = DOCK_PRESS.lock().unwrap();
    // The cached boundary is evidence only when it was observed after the press. With an auto-hidden
    // Dock, the reveal that follows a press has not updated the rectangle yet, and an absent or
    // older rectangle would otherwise read as "the pointer left the Dock" and drop a live press.
    let on_dock = match (dock.list, dock.list_at, *press) {
        (Some(_), Some(at), Some(press)) if at > press.at => Some(dock_hit_contains(dock, pointer)),
        (Some(_), _, None) => Some(dock_hit_contains(dock, pointer)),
        _ => None,
    };
    let press_tuple = press.map(|press| (press.session, press.at, press.point));
    let latched_rect =
        (*latch).and_then(|(pid, hit)| hit.consistent_with(dock).then_some((pid, hit.lane)));
    let (latched_now, press_now) =
        decisions::released_by_pointer(latched_rect, press_tuple, pointer, on_dock);
    if latched_now.is_none() {
        *latch = None;
    }
    *press = press_now.map(|(session, at, point)| DockPress { session, at, point });
}

// ---------------------------------------------------------------------------------------------
// Hover peek: bringing a card's window forward while the pointer rests on it
// ---------------------------------------------------------------------------------------------
//
// What this is, and why it is not a z-order trick: macOS has no way to lift another application's
// window without activating that application (measured 2026-11-24: the SLPS front-switch and the
// synthetic key click reorder nothing while the target is not frontmost). So a peek is one real
// activation, and leaving the card is a second one back. Every rule that keeps that safe lives in
// `peek`; this section owns only the state, the worker and the system calls.

/// The peek's state. Main thread only.
struct PeekState {
    /// The pure decision state: which card is armed, which card is up.
    model: Mod,
    armed_at: Option<Instant>,
    /// The front the peek took, while it is up.
    origin: Option<Origin>,
    /// A worker is preparing the raise for this generation, the card it is for, and whether it is a
    /// RETARGET of a peek that is already up (which keeps the origin instead of taking a new one).
    /// The model's `armed` is cleared when the worker starts, so this is the only thing that can tell
    /// a tick whether the pointer still rests on the card the raise belongs to.
    raising: Option<(u64, PeekTarget, bool)>,
    /// Whether this exact target has already been observed holding the front. A restore may wait
    /// through the activation transit only before that first observation; afterwards the origin
    /// holding the front is the user's own switch back.
    target_was_front: bool,
    /// The raise generation whose exact focus arrival proves `target_was_front`.
    target_raise_generation: Option<u64>,
    /// When that raise began; same-application focus events before this are stale.
    target_raise_started_at: Option<Instant>,
    /// The previous previewed window during a retarget whose replacement has not landed yet.
    handoff_from: Option<PeekTarget>,
    /// A retarget target whose focus answer was unreadable; it does not retry until the pointer
    /// leaves and returns, so one resting hover cannot repeat a synchronous AX wait forever.
    retarget_blocked: Option<PeekTarget>,
}

impl PeekState {
    const EMPTY: Self = Self {
        model: Mod::new(),
        armed_at: None,
        origin: None,
        raising: None,
        target_was_front: false,
        target_raise_generation: None,
        target_raise_started_at: None,
        handoff_from: None,
        retarget_blocked: None,
    };
}

/// The origin a new first preview inherits from an unresolved failed handoff.
///
/// When replacement target C disappears before landing, the previous preview B can still hold the
/// front while the restore decides whether the original front A is owed. A new card hovered in that
/// narrow window must not sample B as a fresh origin: that would erase the debt to A. Only an
/// unresolved handoff restore inherits; ordinary restores do not, because a later interaction has
/// already become a new focus decision.
fn unresolved_failed_handoff(restores: &[PeekRestore], _now: Instant) -> Option<PeekRestore> {
    restores
        .iter()
        .rev()
        .copied()
        .find(|restore| restore.handoff_from.is_some() && restore.underlay_started_at.is_none())
}

/// Whether the restore activation for a failed handoff still has to prove its exact landing.
fn handoff_restore_raise_pending() -> bool {
    let mut pending = HANDOFF_RESTORE_RAISE.lock().unwrap();
    let Some((generation, issued_at)) = *pending else {
        return false;
    };
    if crate::window_collector::raise_delivery_observed(generation)
        || !crate::window_collector::raise_intent_current(generation)
        || issued_at.elapsed() > peek::RESTORE_RETRY_WINDOW
    {
        *pending = None;
        return false;
    }
    true
}

/// A raise a worker prepared: the peek state it belongs to and whether the target was confirmed.
struct PeekRaise {
    generation: u64,
    target: PeekTarget,
    /// This raise continues an existing peek instead of starting one: the origin stays.
    retarget: bool,
    /// The front the peek will take the window from. Sampled on the main thread BEFORE the worker
    /// runs: reading it afterwards could read the target itself.
    origin: Origin,
    /// The worker's identity and presence check: an unconfirmed target is not activated.
    verified: bool,
}

/// One restore the main thread performs: give the front back to `origin` (and to its window).
#[derive(Clone, Copy, Debug)]
struct PeekRestore {
    /// Whether this callback has already spent its one Accessibility attempt on this request: the
    /// teardown collects everything and drains once, and a request that just came back "not yet" must
    /// not be queried again inside the same callback.
    tried_in_this_callback: bool,
    /// The window the restore is undoing. Its application must still hold the front when the
    /// restore runs, or the restore is dropped rather than dragging the front back.
    peeked: PeekTarget,
    origin: i32,
    focused_window: Option<u32>,
    /// The external application a settings-origin restore must place underneath the settings
    /// window again. `None` for ordinary external origins, which already carry that order in
    /// their own pid.
    underlay: Option<Underlay>,
    /// When the intermediate underlay front-switch was issued. Settings is restored only after that
    /// switch is observed (or a short timeout expires), or the two activations can race and leave
    /// the peeked application underneath settings again.
    underlay_started_at: Option<Instant>,
    /// When the internal front-switch was first observed focused on the exact underlay window.
    /// Before that point the previewed sibling may still be focus handoff; after it, focus back
    /// on that sibling is the user's own choice.
    underlay_observed_at: Option<Instant>,
    /// When the exact AX ordering repair was posted for the underlay. `AXUIElementPerformAction`
    /// returns after posting the action, not after the target application has processed it, so the
    /// settings restore waits one short bounded beat before taking the front back.
    underlay_settled_at: Option<Instant>,
    /// Whether the target activation was observed before the restore was requested.
    target_was_front: bool,
    /// The previous previewed window while a retarget to `peeked` is still in flight.
    handoff_from: Option<PeekTarget>,
    /// The raise generation whose exact delivery can arrive after this request was queued.
    target_raise_generation: Option<u64>,
    /// When the restore was requested. A restore that cannot confirm the front keeps its request
    /// for a bounded window and then gives up, so an unreadable front can neither strand the peek
    /// nor let the restore run long after the user moved on.
    requested_at: Instant,
}

static PEEK: MainThreadSlot<PeekState> = unsafe { MainThreadSlot::new(PeekState::EMPTY) };
static PEEK_RAISES_READY: LazyLock<Mutex<Vec<PeekRaise>>> =
    LazyLock::new(|| Mutex::new(Vec::new()));
static PEEK_RESTORES_READY: LazyLock<Mutex<Vec<PeekRestore>>> =
    LazyLock::new(|| Mutex::new(Vec::new()));
/// The exact restore raise issued for a failed handoff, while its focus landing is still unproven.
static HANDOFF_RESTORE_RAISE: LazyLock<Mutex<Option<(u64, Instant)>>> =
    LazyLock::new(|| Mutex::new(None));
/// How many attempts the post-`stop()` restore schedule makes, and the longest it sleeps between
/// two of them. The schedule is aimed at the oldest request's deadline; these only bound how finely.
const RESTORE_SETTLE_ATTEMPTS: usize = 4;
/// One live settle schedule at a time (see `schedule_peek_restore_settle`).
static RESTORE_SETTLE_ACTIVE: AtomicBool = AtomicBool::new(false);
static RESTORE_SETTLE_CALLBACK_PENDING: AtomicBool = AtomicBool::new(false);
static PEEK_RESTORE_DRAINING: AtomicBool = AtomicBool::new(false);
static UNDERLAY_AX_PREPARATIONS: LazyLock<Mutex<std::collections::HashSet<(i32, u32, u64)>>> =
    LazyLock::new(|| Mutex::new(std::collections::HashSet::new()));
/// Room left before the deadline for the main-thread hop and one Accessibility read.
const RESTORE_SETTLE_MARGIN: Duration = Duration::from_millis(120);
/// How long a settings restore waits for the intermediate underlay front-switch to be observed.
/// The activation notification normally drains this queue much sooner; the timeout only keeps a
/// failed underlay activation from stranding the settings restore itself.
const UNDERLAY_ACTIVATION_WAIT: Duration = Duration::from_millis(160);

/// Peeks committed since launch. A scenario asserts the delta, not the value.
static PEEK_RAISES: AtomicU64 = AtomicU64::new(0);
/// Restores performed since launch. The counter next to the raises: a raise without a restore is
/// exactly the failure mode that leaves a window in front for good.
static PEEK_RESTORES: AtomicU64 = AtomicU64::new(0);
/// The exact origin window the newest restore was issued for, for e2e assertion. Zero means none.
static LAST_RESTORE_EXPECTED_WID: AtomicU64 = AtomicU64::new(0);

/// Whether the peek is switched on. Read by the tick, the e2e report and the settings page.
pub(crate) fn peek_is_enabled() -> bool {
    PEEK_ENABLED.load(Ordering::Acquire)
}

/// The settings switch (or a reload) changed the peek. Turning it off while a peek is up gives the
/// front back first: the switch must never strand an activation whose card is gone.
pub(crate) fn apply_peek_config_change(enabled: bool) {
    PEEK_ENABLED.store(enabled, Ordering::Release);
    if !enabled {
        restore_peek();
    }
}

/// The front application as the peek's rules read it. Main thread only: `NSWorkspace`
/// `frontmostApplication` is an AppKit call.
fn peek_frontmost() -> Frontmost {
    let pid = crate::ffi::frontmost_app_info().1;
    if pid <= 0 {
        return Frontmost::Unknown;
    }
    if pid == std::process::id() as i32 {
        return Frontmost::Own { pid };
    }
    Frontmost::Other {
        pid,
        focused_window: None,
    }
}

/// Why a card cannot be peeked at, if it cannot.
fn peek_refusal_for(window: Option<&windows::PreviewWindow>) -> Option<peek::PeekRefusal> {
    let window = window?;
    if window.wid == 0 {
        return Some(peek::PeekRefusal::NoWindow);
    }
    if window.app_hidden {
        return Some(peek::PeekRefusal::AppHidden);
    }
    if window.minimized {
        return Some(peek::PeekRefusal::Minimized);
    }
    if window.other_desktop {
        return Some(peek::PeekRefusal::OtherDesktop);
    }
    None
}

/// Run the peek's decision for this tick and act on it.
///
/// Called from `tick` after the panel sampled the pointer, so the card this reads is the card the
/// hover plate draws.
fn step_peek(now: Instant, zone: layout::PointerZone) {
    let Ok(mut slot) = PEEK.lock() else {
        return;
    };
    let state = &mut *slot;
    // A press on the Dock is the user's own switch. A peek that is up gives the front back at once;
    // no new peek starts before the Dock's own activation lands.
    if PEEK_PRESSED.swap(false, Ordering::AcqRel) {
        if state.model.peeked().is_some() {
            drop(slot);
            restore_peek();
        } else {
            // Nothing is up: the pointer is on the card the user just pressed, and the Dock's own
            // activation is on its way. That card stays quiet until the pointer leaves it.
            state.model.clear();
            state.origin = None;
            if let Some((pid, wid)) = panel::peek_body_index(zone).and_then(panel::window_at_index)
            {
                state.model.hold(PeekTarget { pid, wid });
            }
            state.armed_at = None;
        }
        return;
    }
    // A peek that is up is watched against the system first: the user switching away themselves
    // must win over anything the pointer does next.
    if let Some(target) = state.model.peeked() {
        let origin = state.origin.as_ref().map(|origin| origin.pid);
        let origin_running = origin.is_some_and(windows::process_is_running);
        // The window, not only its process: an application that closed or minimized the window it
        // was previewing no longer owns the front for us, even though its process is alive.
        // The window has to still be something the peek may show: a minimized window is still
        // listed by the WindowServer, so presence alone would keep a peek up for a card that no
        // longer describes anything on screen.
        // Only a confirmed "gone" ends a live peek: a query that cannot answer is not evidence that
        // the window disappeared, and discarding the peek on one failed read would throw away the
        // origin the later restore needs.
        let target_alive = windows::process_is_running(target.pid)
            && windows::previewability_now(target.pid, target.wid) != windows::Previewability::Gone;
        let front_now = peek_frontmost();
        if !state.target_was_front
            && state
                .target_raise_generation
                .is_some_and(crate::window_collector::raise_delivery_observed)
        {
            // The raise generation is exact-window evidence from the WindowServer/AX delivery
            // record. A same-application pid match cannot provide this fact: that pid was already
            // frontmost before the window switch. Only the false-to-true transition releases a
            // blocked retarget; otherwise a post-delivery unreadable answer would retry forever.
            state.target_was_front = true;
            state.handoff_from = None;
            state.retarget_blocked = None;
        }
        let delivery_user_moved = state
            .target_raise_generation
            .is_some_and(crate::window_collector::raise_delivery_user_moved);
        if state.target_was_front || delivery_user_moved {
            let event = crate::window_collector::focused_window_event(target.pid);
            let event_user_moved = state.target_raise_generation.is_some_and(|generation| {
                crate::window_collector::raise_delivery_event_is_user_move(generation, event)
            });
            if delivery_user_moved || event_user_moved {
                // A pid-only front sample cannot see this same-application move. The focus event
                // is exact-window evidence that the preview no longer owns the front.
                drop(slot);
                hold_peek_card(ClearReason::UserSwitched);
                return;
            }
        }
        match peek::watch_peek(target, origin, origin_running, target_alive, front_now) {
            // A live peek continues into the SAME pointer decision the rest of this function
            // makes: the pointer leaving its card is what ends a peek, and an early return here
            // was what kept a peek up forever after the pointer had moved to the title box, the
            // panel padding or another card.
            PeekWatch::Keep => {}
            PeekWatch::Forget(reason) => {
                drop(slot);
                hold_peek_card(reason);
                return;
            }
        }
    }
    // A raise is being prepared. The user may have left its card while the worker ran, and that
    // leave retires the request HERE: the model has no `armed` entry to compare while the worker
    // owns it, and a stale request would otherwise commit after the pointer had left and come back.
    if let Some((generation, target, retarget)) = state.raising {
        let still_there = panel::peek_body_index(zone)
            .and_then(panel::window_at_index)
            .is_some_and(|(pid, wid)| pid == target.pid && wid == target.wid);
        if !still_there {
            PEEK_GENERATION.fetch_add(1, Ordering::AcqRel);
            state.raising = None;
            state.armed_at = None;
            if retarget {
                // A peek is still up on its previous card: only the switch to this one is cancelled.
                // The origin and the peek survive, or leaving would have nothing to give back.
                log_debug!(
                    "[dock-preview] peek retarget cancelled: the pointer left pid={} wid={} gen={generation}",
                    target.pid,
                    target.wid
                );
            } else {
                state.origin = None;
                state.model.hold(target);
                log_debug!(
                    "[dock-preview] peek raise retired: the pointer left pid={} wid={} gen={generation}",
                    target.pid,
                    target.wid
                );
            }
        }
        // While a raise is being prepared nothing new is armed and nothing is replaced.
        return;
    }
    let hovered_window = panel::peek_body_index(zone)
        .and_then(panel::window_at_index)
        .and_then(|(pid, wid)| panel::item_window(pid, wid));
    let hovered = hovered_window.as_ref().map(|window| PeekTarget {
        pid: window.pid,
        wid: window.wid,
    });
    if state
        .retarget_blocked
        .is_some_and(|blocked| hovered != Some(blocked))
    {
        state.retarget_blocked = None;
    }
    if state.model.peeked().is_some() && peek::retarget_is_blocked(state.retarget_blocked, hovered)
    {
        state.model.disarm();
        state.armed_at = None;
        return;
    }
    let frontmost = peek_frontmost();
    // The settings window is a real user-facing baseline, unlike the switcher and preview panels.
    // Its identity is read only while a body hover could start a NEW peek; a live peek's watch does
    // not need this sample, and reading it on every tick would put AppKit queries on the hot path.
    let own_front_is_settings = state.model.peeked().is_none()
        && matches!(frontmost, Frontmost::Own { .. })
        && hovered.is_some()
        && crate::settings::key_settings_window_cgwid().is_some();
    let input = PeekInput {
        enabled: peek_is_enabled() && is_enabled(),
        zone,
        hovered,
        hovered_previewable: peek_refusal_for(hovered_window.as_ref()),
        frontmost,
        own_front_is_settings,
        press_pending: false,
        armed_at: state.armed_at,
        now,
        armed_on_this_card: state.model.armed().is_some() && state.model.armed() == hovered,
    };
    match peek::peek_decision(&state.model, &input) {
        PeekDecision::Idle => {}
        PeekDecision::Arm { target, at } => {
            state.model.arm(target);
            state.armed_at = Some(at);
        }
        PeekDecision::Peek { target } => {
            // A replacement that vanished before landing leaves a narrow decision open: the
            // previous preview may still hold the front, but the original front has not been
            // restored yet. Do not let a new first peek sample that transitional window as its
            // origin. Keep the card armed and wait for the handoff's bounded decision instead; once
            // it resolves, the sample below either names the restored original front or the window
            // the user deliberately kept.
            {
                let queue = PEEK_RESTORES_READY.lock().unwrap();
                if unresolved_failed_handoff(&queue, now).is_some()
                    || handoff_restore_raise_pending()
                {
                    state.armed_at = Some(now + peek::PEEK_DELAY);
                    return;
                }
            }
            let generation = PEEK_GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
            state.armed_at = None;
            state.model.disarm();
            // Sampled before the worker can start. A same-application card may pass the decision
            // when its target is another window, so the origin must name that exact sibling.
            let Some(origin) = peek_origin_now() else {
                return;
            };
            match peek::same_app_start(origin.pid, origin.focused_window, target) {
                peek::SameAppStart::Proceed => {}
                peek::SameAppStart::AlreadyFocused => {
                    // The exact origin sample is authoritative: when it names this very card,
                    // there is no window switch to make. Hold the card quiet so the hover does
                    // not repeat an Accessibility query every delay period.
                    log_debug!(
                        "[dock-preview] same-app peek skipped: target already focused pid={} wid={}",
                        target.pid,
                        target.wid
                    );
                    state.model.hold(target);
                    return;
                }
                peek::SameAppStart::OriginUnreadable => {
                    // A same-application peek is a switch between sibling windows. Without the exact
                    // origin window there is nothing safe to restore, so this hover stays quiet rather
                    // than leaving the user on whichever sibling the preview raised.
                    log_debug!(
                        "[dock-preview] same-app peek refused: focused origin unreadable pid={} wid={}",
                        target.pid,
                        target.wid
                    );
                    state.model.hold(target);
                    return;
                }
            }
            let identity = CURRENT_APP
                .lock()
                .unwrap()
                .as_ref()
                .map(|app| (app.identity_key.clone(), app.process_start_time_us));
            let Some((identity_key, process_start_time_us)) = identity else {
                return;
            };
            state.raising = Some((generation, target, false));
            state.origin = Some(origin.clone());
            if !start_peek_raise(
                generation,
                target,
                origin.clone(),
                identity_key,
                process_start_time_us,
                false,
            ) {
                state.raising = None;
                state.origin = None;
            }
        }
        PeekDecision::Retarget { target } => {
            // The peek stays up; only the raised window changes. The origin is NOT re-sampled: it is
            // still the application the user came from, and leaving the panel must return there.
            if state.origin.is_none() {
                return;
            }
            let generation = PEEK_GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
            state.armed_at = None;
            state.model.disarm();
            let identity = CURRENT_APP
                .lock()
                .unwrap()
                .as_ref()
                .map(|app| (app.identity_key.clone(), app.process_start_time_us));
            let Some((identity_key, process_start_time_us)) = identity else {
                return;
            };
            let origin = state.origin.clone().expect("checked above");
            state.raising = Some((generation, target, true));
            if !start_peek_raise(
                generation,
                target,
                origin,
                identity_key,
                process_start_time_us,
                true,
            ) {
                state.raising = None;
            }
        }
        PeekDecision::Restore => {
            drop(slot);
            restore_peek();
        }
        PeekDecision::Forget => {
            state.model.disarm();
            state.armed_at = None;
        }
    }
}

/// Prepare an underlay's exact AX element on a worker, bounded to one retry. This runs outside the
/// target validation path so a slow underlay application cannot delay the preview itself.
fn prepare_underlay_ax_element(underlay: Underlay) {
    let key = (underlay.pid, underlay.wid, underlay.process_start_time_us);
    {
        let mut preparations = UNDERLAY_AX_PREPARATIONS.lock().unwrap();
        if !preparations.insert(key) {
            return;
        }
    }
    let spawned = std::thread::Builder::new()
        .name("com.eacryo.oh-my-tab.dock-preview-underlay-ax".to_string())
        .spawn(move || {
            objc2::rc::autoreleasepool(|_pool| {
                let prepared =
                    crate::window_collector::prepare_window_ax_element(underlay.pid, underlay.wid);
                if !prepared {
                    std::thread::sleep(Duration::from_millis(50));
                    let _ = crate::window_collector::prepare_window_ax_element(
                        underlay.pid,
                        underlay.wid,
                    );
                }
            });
            UNDERLAY_AX_PREPARATIONS.lock().unwrap().remove(&key);
        });
    if spawned.is_err() {
        UNDERLAY_AX_PREPARATIONS.lock().unwrap().remove(&key);
    }
}

/// Our own front as a peek origin, but only when it is the settings window itself. The switcher
/// and preview panels are transient surfaces: restoring them would re-enter the interface the user
/// was leaving, while restoring settings returns to the window they were actually using.
fn own_settings_origin() -> Option<Origin> {
    let wid = crate::settings::key_settings_window_cgwid()?;
    let own_pid = std::process::id() as i32;
    let underlay = crate::window_collector::first_regular_window_below(wid, own_pid).and_then(
        |(pid, underlay_wid)| {
            crate::app_identity::proc_start_time_us(pid).map(|process_start_time_us| Underlay {
                pid,
                wid: underlay_wid,
                process_start_time_us,
            })
        },
    );
    if let Some(underlay) = underlay {
        prepare_underlay_ax_element(underlay);
    }
    Some(Origin {
        pid: std::process::id() as i32,
        focused_window: Some(wid),
        underlay,
    })
}

/// The front an activation would take the window from, or `None` when there is nothing sensible to
/// give the front back to (no front, an own transient surface, or the card's own application).
fn peek_origin_now() -> Option<Origin> {
    let front = crate::ffi::frontmost_app_info().1;
    if front <= 0 {
        return None;
    }
    if front == std::process::id() as i32 {
        return own_settings_origin();
    }
    Some(Origin {
        pid: front,
        // One Accessibility round trip with a short timeout, on the main thread right before the
        // activation: a restore should put back the window the user was looking at, not whichever
        // window of that application ends up first.
        focused_window: unsafe { crate::window_collector::focused_window_cgwid(front) },
        underlay: None,
    })
}

/// Prepare the raise on a worker: identity and presence both need Accessibility for some windows,
/// and the main thread must not wait on an application that does not answer.
fn start_peek_raise(
    generation: u64,
    target: PeekTarget,
    origin: Origin,
    identity_key: String,
    process_start_time_us: Option<u64>,
    retarget: bool,
) -> bool {
    let spawn = std::thread::Builder::new()
        .name("com.eacryo.oh-my-tab.dock-preview-peek".to_string())
        .spawn(move || {
            // The identity check reads `NSRunningApplication` and autoreleased strings, and this is a
            // fresh thread with no pool of its own: every hover would otherwise leak that thread's
            // Objective-C temporaries.
            let verified = objc2::rc::autoreleasepool(|_pool| {
                windows::process_identity_matches(target.pid, &identity_key, process_start_time_us)
                    && windows::window_presence(target.pid, target.wid)
                        == decisions::WindowPresence::Present
            });
            // A settings-origin restore may need this exact underlay element moments later. Preparing
            // it here keeps the AX enumeration off the main thread and populates the same cache the
            // synchronous ordering repair uses.
            if let Some(underlay) = origin.underlay {
                let _ = crate::window_collector::get_ax_windows_for_pid_fresh(underlay.pid);
            }
            if !verified {
                log_debug!(
                    "[dock-preview] peek target not confirmed pid={} wid={}",
                    target.pid,
                    target.wid
                );
            }
            PEEK_RAISES_READY.lock().unwrap().push(PeekRaise {
                generation,
                target,
                origin,
                verified,
                retarget,
            });
            post_event_to_main();
        });
    spawn.is_ok()
}

/// Drain the workers' validated raises and perform the switch on the main thread.
fn drain_peek_raises() {
    let ready: Vec<PeekRaise> = {
        let mut queue = PEEK_RAISES_READY.lock().unwrap();
        std::mem::take(&mut *queue)
    };
    for raise in ready {
        let current = PEEK_GENERATION.load(Ordering::Acquire);
        let Ok(mut slot) = PEEK.lock() else {
            return;
        };
        let state = &mut *slot;
        if raise.generation != current
            || state.raising.map(|(generation, _, _)| generation) != Some(raise.generation)
        {
            // The peek was restored, replaced or forgotten while the worker ran: nothing to do,
            // and the state that replaced it must not be touched.
            if state.raising.map(|(generation, _, _)| generation) == Some(raise.generation) {
                state.raising = None;
                // A cancelled RETARGET leaves the peek up: only a first raise drops the origin.
                if !raise.retarget {
                    state.origin = None;
                }
            }
            continue;
        }
        let retarget = state
            .raising
            .map(|(_, _, retarget)| retarget)
            .unwrap_or(false);
        state.raising = None;
        if !raise.verified {
            if !retarget {
                state.origin = None;
            }
            state.armed_at = None;
            continue;
        }
        let target = raise.target;
        // The validation ran on a worker and the panel kept ticking while it ran. Between the arm
        // and this commit the pointer may have left the card (the raise then belongs to nobody), the
        // card may have become unpokeable (a minimized or other-desktop window), or the user may have
        // switched applications themselves (the origin sampled at arm time is stale, and committing
        // would take the front back from where they went).
        // The pointer is hit against the panel's geometry and the real cursor rather than the zone
        // the last tick stored: a worker can return between two ticks, and the stored zone is then
        // up to one frame stale. The window's current state is read from the system too -- the
        // card's copy of "minimized / hidden / other desktop" is as old as the panel.
        let hovered_now =
            panel::window_under_pointer().and_then(|(pid, wid)| panel::item_window(pid, wid));
        let still_hovered_initial = hovered_now
            .as_ref()
            .is_some_and(|window| window.pid == target.pid && window.wid == target.wid);
        // The switch itself waits for a confirmed "present": an unreadable window is not raised.
        let still_pokeable = peek_refusal_for(hovered_now.as_ref()).is_none()
            && windows::previewability_now(target.pid, target.wid)
                == windows::Previewability::Present;
        let front_now = peek_frontmost();
        // A first raise expects the front to still be the origin. A RETARGET expects it to still be
        // the application whose window is currently peeked: that is the switch this one continues.
        let front_pid_initial = match front_now {
            Frontmost::Other { pid, .. } | Frontmost::Own { pid } => Some(pid),
            Frontmost::Unknown => None,
        };
        let own_pid = std::process::id() as i32;
        let current_settings_key = if !retarget && raise.origin.pid == own_pid {
            crate::settings::key_settings_window_cgwid()
        } else {
            None
        };
        let origin_key_ok = settings_origin_still_key(
            retarget,
            raise.origin.pid,
            own_pid,
            raise.origin.focused_window,
            current_settings_key,
        );
        // A pid match cannot see a deliberate move between sibling windows. Before a same-app
        // first raise the focus must still be the exact origin sibling; before EVERY retarget it
        // must still be the exact previewed window whose switch this one continues. The original
        // application is only where the final restore goes; it is not the focus owner of a retarget.
        let focus_reference = peek::raise_focus_reference(
            retarget,
            state.model.peeked(),
            raise.origin.pid,
            raise.origin.focused_window,
            target,
        );
        if state
            .target_raise_generation
            .is_some_and(crate::window_collector::raise_delivery_observed)
        {
            state.target_was_front = true;
            state.handoff_from = None;
        }
        if retarget
            && state
                .target_raise_generation
                .is_some_and(crate::window_collector::raise_delivery_user_moved)
        {
            // The user already moved away from the current preview while this worker was out.
            // Returning to the same window before the worker finishes does not resurrect the
            // retarget: ownership ended with the recorded move.
            drop(slot);
            hold_peek_card(ClearReason::UserSwitched);
            continue;
        }
        let reference_focused = match (front_pid_initial, focus_reference) {
            (Some(front), Some(reference)) if front == reference.pid => unsafe {
                crate::window_collector::focused_window_cgwid(reference.pid)
            },
            _ => None,
        };
        let focus_check =
            peek::raise_focus_check(front_pid_initial, focus_reference, reference_focused);
        let focus_ok_initial = matches!(
            focus_check,
            peek::RaiseFocusCheck::NotRequired | peek::RaiseFocusCheck::Matches
        );
        // The focus query above is a synchronous Accessibility round trip. The user can move the
        // pointer or the front while it is in flight, so neither the earlier hit nor the earlier
        // front sample may authorize the activation after the query returns.
        let hovered_now =
            panel::window_under_pointer().and_then(|(pid, wid)| panel::item_window(pid, wid));
        let still_hovered = still_hovered_initial
            && hovered_now
                .as_ref()
                .is_some_and(|window| window.pid == target.pid && window.wid == target.wid);
        let front_now = peek_frontmost();
        let front_pid = match front_now {
            Frontmost::Other { pid, .. } | Frontmost::Own { pid } => Some(pid),
            Frontmost::Unknown => None,
        };
        let front_ok = origin_key_ok
            && front_pid == front_pid_initial
            && match front_pid {
                Some(pid) if retarget => state.model.peeked().map(|peeked| peeked.pid) == Some(pid),
                Some(pid) => pid == raise.origin.pid,
                None => false,
            };
        let focus_ok = focus_ok_initial;
        if !still_hovered || !still_pokeable || !front_ok || !focus_ok {
            log_debug!(
                "[dock-preview] peek raise dropped: hovered={still_hovered} pokeable={still_pokeable} front_ok={front_ok} focus_ok={focus_ok} origin_key={origin_key_ok} retarget={retarget}"
            );
            state.armed_at = None;
            // A retarget that cannot land leaves the previous peek up, so the origin stays owned.
            if retarget {
                match peek::retarget_focus_failure(focus_check, state.target_was_front) {
                    peek::RetargetFocusFailure::EndOwnership => {
                        // A positive exact mismatch after the current target was observed is the
                        // user's own move inside the previewed application. Ownership ends here;
                        // restoring would undo that move.
                        drop(slot);
                        hold_peek_card(ClearReason::UserSwitched);
                        continue;
                    }
                    peek::RetargetFocusFailure::BlockRetry => {
                        // A mismatch before the current target's arrival is still activation
                        // transit, and no answer is not evidence of user movement. Neither may
                        // turn a resting hover into a synchronous AX retry every dwell period.
                        state.retarget_blocked = Some(target);
                    }
                    peek::RetargetFocusFailure::Other => {}
                }
            } else {
                state.origin = None;
                state.model.hold(target);
            }
            continue;
        }
        if state
            .target_raise_generation
            .is_some_and(crate::window_collector::raise_delivery_observed)
        {
            state.target_was_front = true;
            state.handoff_from = None;
        }
        if retarget {
            // Use the exact reference this commit just validated, not the shared delivery record:
            // in a chain the record can lag a window that AX already confirmed as focused. Until
            // the replacement is observed, that validated window is the legitimate handoff owner.
            state.handoff_from = focus_reference;
        } else {
            state.handoff_from = None;
        }
        state.model.commit(target);
        state.target_was_front = false;
        state.target_raise_generation = None;
        state.target_raise_started_at = None;
        state.retarget_blocked = None;
        drop(slot);
        if retarget {
            log_debug!(
                "[dock-preview] peek retarget pid={} wid={} (the previous window gives way in place)",
                target.pid,
                target.wid
            );
            crate::e2e_state::record("dock_preview_peek_retarget");
        } else {
            log_debug!(
                "[dock-preview] peek pid={} wid={} from pid={}",
                target.pid,
                target.wid,
                raise.origin.pid
            );
            PEEK_RAISES.fetch_add(1, Ordering::Relaxed);
            crate::e2e_state::record("dock_preview_peek");
        }
        // The activation pair and the exact-window landing are the switcher's own; a peek is the
        // same switch with a shorter life, so it goes through the same call.
        let raise_started_at = Instant::now();
        let raise_generation =
            crate::overlay::activate_and_raise(target.pid, target.wid, false, false);
        // A peeked application comes forward and its windows are ordered above ours: the preview
        // must stay visible over it, or the pointer would be hovering a panel the user cannot see.
        panel::order_front();
        if raise_generation != 0 {
            if let Ok(mut slot) = PEEK.lock() {
                if slot.model.peeked() == Some(target) {
                    slot.target_raise_generation = Some(raise_generation);
                    slot.target_raise_started_at = Some(raise_started_at);
                    if crate::window_collector::raise_delivery_observed(raise_generation) {
                        slot.target_was_front = true;
                        slot.handoff_from = None;
                        slot.retarget_blocked = None;
                    }
                }
            }
        }
    }
}

/// Reset the peek for a new panel session.
///
/// A hidden panel and a disabled feature both end the session's peek state: the model (including a hold keyed on a
/// card of the old panel), the origin, the in-flight raise and the prepared queues. The generation
/// is bumped so a worker that was running across the reset cannot commit into the next session.
fn peek_session_reset() {
    if let Ok(mut slot) = PEEK.lock() {
        slot.model.clear();
        slot.armed_at = None;
        slot.origin = None;
        slot.raising = None;
        slot.target_was_front = false;
        slot.target_raise_generation = None;
        slot.target_raise_started_at = None;
        slot.handoff_from = None;
        slot.retarget_blocked = None;
    }
    PEEK_GENERATION.fetch_add(1, Ordering::AcqRel);
    PEEK_RAISES_READY.lock().unwrap().clear();
    // The restore queue is deliberately NOT cleared: a restore was already decided for a peek that
    // took the front, and the panel closing is exactly when it matters. It carries its own request
    // time (and the window it is undoing) so it can decide without the model, and it stops at
    // RESTORE_RETRY_WINDOW, so it cannot outlive the interaction.
}

/// Release the peek's hold once the pointer has left the card it was holding.
fn release_peek_hold_if_left(zone: layout::PointerZone) {
    let Ok(mut slot) = PEEK.lock() else {
        return;
    };
    let state = &mut *slot;
    let Some(held) = state.model.held() else {
        return;
    };
    let hovered = panel::peek_body_index(zone).and_then(panel::window_at_index);
    let still_on_card = hovered.is_some_and(|(pid, wid)| pid == held.pid && wid == held.wid);
    if !still_on_card {
        state.model.release_hold();
    }
}

/// Release anything the peek holds while no panel is up: a restore for a peek that did not end on
/// its own, and an arm that can never fire because its card is gone.
fn release_peek() {
    let holds_empty = PEEK
        .lock()
        .map(|slot| slot.model.is_idle() && slot.raising.is_none())
        .unwrap_or(true);
    if holds_empty {
        return;
    }
    restore_peek();
}

/// Either end of a peek quit: the peeked application loses the show, the origin loses the
/// application the front is owed back to.
fn handle_peek_app_terminated(pid: i32) {
    let (peeked_pid, origin_pid) = match PEEK.lock() {
        Ok(slot) => (
            slot.model.peeked().map(|target| target.pid),
            slot.origin.as_ref().map(|origin| origin.pid),
        ),
        Err(_) => return,
    };
    if peeked_pid == Some(pid) {
        forget_peek(ClearReason::TargetGone);
    } else if origin_pid == Some(pid) {
        forget_peek(ClearReason::OriginGone);
    }
}

/// One peek target as `--e2e-state` publishes it.
fn json_target(target: PeekTarget) -> String {
    format!("{{\"pid\": {}, \"wid\": {}}}", target.pid, target.wid)
}

/// Take the peek's own restore and every parked one into the queue, without draining it.
///
/// This is the collection half of the teardown: `restore_peek` would drain immediately, which is the
/// second synchronous AX pass this function exists to avoid.
fn collect_peek_then_park_restores() {
    let (target, origin, target_was_front, handoff_from, target_raise_generation) = {
        let Ok(mut slot) = PEEK.lock() else {
            return;
        };
        let state = &mut *slot;
        let target = state.model.forget();
        let target_was_front = state.target_was_front;
        let handoff_from = state.handoff_from;
        let target_raise_generation = state.target_raise_generation;
        state.target_was_front = false;
        state.target_raise_generation = None;
        state.target_raise_started_at = None;
        state.handoff_from = None;
        state.retarget_blocked = None;
        (
            target,
            state.origin.take(),
            target_was_front,
            handoff_from,
            target_raise_generation,
        )
    };
    if let (Some(target), Some(origin)) = (target, origin) {
        PEEK_RESTORES_READY.lock().unwrap().push(PeekRestore {
            tried_in_this_callback: false,
            peeked: target,
            origin: origin.pid,
            focused_window: origin.focused_window,
            underlay: origin.underlay,
            underlay_started_at: None,
            underlay_observed_at: None,
            underlay_settled_at: None,
            target_was_front,
            handoff_from,
            target_raise_generation,
            requested_at: Instant::now(),
        });
    }
    let committed = CLICK_COMMITTED.load(Ordering::Acquire);
    let now = Instant::now();
    let parked: Vec<PeekRestore> = match PARKED_RESTORES.lock() {
        Ok(mut parked) => parked
            .drain(..)
            .filter(|(intent, _)| *intent >= committed)
            .map(|(_, mut restore)| {
                restore.requested_at = now;
                restore
            })
            .collect(),
        Err(_) => Vec::new(),
    };
    if !parked.is_empty() {
        PEEK_RESTORES_READY.lock().unwrap().extend(parked);
    }
}

/// Keep draining a pending restore after the feature stopped.
///
/// A restore is bounded by `RESTORE_RETRY_WINDOW` and matters most exactly when the feature is being
/// torn down (the switch was turned off while a peek held the front). The tick that normally retries
/// it has just been stopped, so a short bounded schedule takes over: a handful of delayed attempts,
/// each one main-thread work, none of them after the window closes.
fn schedule_peek_restore_settle() {
    // Idempotent: a restore that is already being retried by a live schedule does not need a second
    // worker, and two workers would drain the same request twice in near-lockstep.
    if RESTORE_SETTLE_ACTIVE.swap(true, Ordering::AcqRel) {
        return;
    }
    if PEEK_RESTORES_READY
        .lock()
        .map(|q| q.is_empty())
        .unwrap_or(true)
    {
        RESTORE_SETTLE_ACTIVE.store(false, Ordering::Release);
        return;
    }
    // The schedule follows the OLDEST request's own deadline rather than a fixed number of polls. A
    // fixed count could stop short of the deadline (a front that becomes readable at 500ms was
    // abandoned at 480ms), and a fixed count that ran to the deadline would poll a dead queue for no
    // reason. The last attempt lands just before `RESTORE_RETRY_WINDOW` closes.
    let deadline = PEEK_RESTORES_READY
        .lock()
        .map(|q| q.iter().map(restore_deadline).min())
        .ok()
        .flatten();
    let Some(deadline) = deadline else {
        return;
    };
    let spawn = std::thread::Builder::new()
        .name("com.eacryo.oh-my-tab.dock-preview-restore-settle".to_string())
        .spawn(move || {
            // A handful of attempts, each aimed at a fraction of the remaining window, so the last
            // one is inside the deadline instead of before it. This thread only times and hops; the
            // drain itself is main-thread work (it reads NSWorkspace and Accessibility).
            for _ in 0..RESTORE_SETTLE_ATTEMPTS {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                // A step derived from the WHOLE window, not from what is left: dividing each round's
                // remaining time by the attempt count shortened every sleep and finished the schedule
                // around 60% of the window (399ms of 600ms), so a front that became readable at 500ms
                // was still dropped.
                //
                // The last attempt is placed `RESTORE_SETTLE_MARGIN` before the deadline, not at it:
                // the drain hops to the main thread and then spends an Accessibility round trip, and
                // a request that arrives at the deadline is dropped before its read for having
                // expired -- which is exactly how a front that became readable at 500ms was still
                // missed.
                std::thread::sleep(
                    (peek::RESTORE_RETRY_WINDOW / (RESTORE_SETTLE_ATTEMPTS as u32 + 1))
                        .min(remaining),
                );
                if PEEK_RESTORES_READY
                    .lock()
                    .map(|q| q.is_empty())
                    .unwrap_or(true)
                {
                    if RESTORE_SETTLE_CALLBACK_PENDING.load(Ordering::Acquire)
                        || PEEK_RESTORE_DRAINING.load(Ordering::Acquire)
                    {
                        std::thread::sleep(Duration::from_millis(50));
                        continue;
                    }
                    RESTORE_SETTLE_ACTIVE.store(false, Ordering::Release);
                    return;
                }
                settle_peek_restores_on_main();
            }
            // The final attempt, placed inside the window so the hop and the read still fit before
            // the request expires. Anything later is cleanup, not a query.
            let left = deadline.saturating_duration_since(Instant::now());
            std::thread::sleep(left.saturating_sub(RESTORE_SETTLE_MARGIN));
            settle_peek_restores_on_main();
            // The final hop is asynchronous when this schedule runs on its worker. Wait for that
            // main-thread drain before cleanup: an expired handoff still has one last exact-focus
            // decision to make, and dropping it here would leave the previous previewed window in
            // front without ever asking whether it owns the restore.
            let callback_wait_deadline = Instant::now() + peek::RESTORE_RETRY_WINDOW;
            while (RESTORE_SETTLE_CALLBACK_PENDING.load(Ordering::Acquire)
                || PEEK_RESTORE_DRAINING.load(Ordering::Acquire))
                && Instant::now() < callback_wait_deadline
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            // That pre-deadline callback may still answer Retry. Give the request its final
            // post-deadline terminal decision on the main thread before any cleanup removes it.
            let terminal_at = deadline + Duration::from_millis(20);
            std::thread::sleep(terminal_at.saturating_duration_since(Instant::now()));
            if PEEK_RESTORES_READY
                .lock()
                .map(|queue| !queue.is_empty())
                .unwrap_or(false)
            {
                settle_peek_restores_on_main();
                let terminal_wait_deadline = Instant::now() + peek::RESTORE_RETRY_WINDOW;
                while (RESTORE_SETTLE_CALLBACK_PENDING.load(Ordering::Acquire)
                    || PEEK_RESTORE_DRAINING.load(Ordering::Acquire))
                    && Instant::now() < terminal_wait_deadline
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
            // Expired requests are removed after the schedule, so they do not sit in the queue until
            // an unrelated event happens to drain them.
            expire_stale_restores();
            RESTORE_SETTLE_ACTIVE.store(false, Ordering::Release);
            // A request that arrived while this schedule was running deserves its own window.
            if RESTORE_SETTLE_CALLBACK_PENDING.load(Ordering::Acquire)
                || PEEK_RESTORE_DRAINING.load(Ordering::Acquire)
                || PEEK_RESTORES_READY
                    .lock()
                    .map(|q| !q.is_empty())
                    .unwrap_or(false)
            {
                std::thread::sleep(Duration::from_millis(50));
                schedule_peek_restore_settle();
            }
        });
    if spawn.is_err() {
        log_debug!("[dock-preview] peek restore settle thread could not start");
        RESTORE_SETTLE_ACTIVE.store(false, Ordering::Release);
        // No synchronous drain here: the caller has already spent this callback's one Accessibility
        // attempt, and a second one is exactly what the budget in `stop()` exists to prevent. The
        // request keeps its window and is retried by the next event or schedule.
    }
}

extern "C" fn on_peek_restore_settle(
    _self: *mut AnyObject,
    _cmd: objc2::runtime::Sel,
    _arg: *mut AnyObject,
) {
    crate::callback_guard::void("dock_preview_peek_restore_settle", || {
        settle_peek_restores_on_main();
        RESTORE_SETTLE_CALLBACK_PENDING.store(false, Ordering::Release);
        if !is_enabled()
            && PEEK_RESTORES_READY
                .lock()
                .map(|q| !q.is_empty())
                .unwrap_or(false)
        {
            schedule_peek_restore_settle();
        }
    });
}

fn settle_peek_restores_on_main() {
    if !is_main_thread() {
        // Hop, never call across threads: the drain reads AppKit. At most one callback may be in
        // flight; a busy main thread must not accumulate a queue of identical drains.
        if RESTORE_SETTLE_CALLBACK_PENDING.swap(true, Ordering::AcqRel) {
            return;
        }
        crate::callback_guard::void("dock_preview_peek_restore_settle_hop", || unsafe {
            let target = controller_target();
            let _: () = msg_send![
                target,
                performSelectorOnMainThread: sel!(dockPreviewPeekRestoreSettle:),
                withObject: std::ptr::null::<AnyObject>(),
                waitUntilDone: false
            ];
        });
        return;
    }
    drain_peek_restores();
}

/// The click intent counter. Every click takes a new value, and a paused restore is tagged with the
/// click that paused it: a LATER click that succeeds supersedes it permanently, which is the only
/// way a slow older validation can be stopped from undoing a switch that has already happened.
static CLICK_INTENT: AtomicU64 = AtomicU64::new(0);
/// Restores parked by a click that has not been validated yet: (intent, restore). Owned by the main
/// thread, so `stop()` can see them (a worker holding them alone would be invisible to the teardown,
/// which would then schedule nothing to bring them back).
static PARKED_RESTORES: LazyLock<Mutex<Vec<(u64, PeekRestore)>>> =
    LazyLock::new(|| Mutex::new(Vec::new()));
/// The newest click whose validation SUCCEEDED. A parked restore from an older intent is obsolete.
static CLICK_COMMITTED: AtomicU64 = AtomicU64::new(0);

fn next_click_intent() -> u64 {
    CLICK_INTENT.fetch_add(1, Ordering::AcqRel) + 1
}

/// Park restores for `intent`, dropping anything a newer successful click has already superseded.
fn park_restores(intent: u64, restores: Vec<PeekRestore>) {
    let committed = CLICK_COMMITTED.load(Ordering::Acquire);
    if intent < committed {
        // A later click already landed: this restore would undo it.
        crate::e2e_state::record("dock_preview_peek_restore_superseded");
        return;
    }
    let mut parked = PARKED_RESTORES.lock().unwrap();
    // A NEWER click takes over everything an older one still holds, even when it has nothing of its
    // own to pause (the first click already took the peek apart). Without the transfer, the older
    // request would be orphaned the moment its result is skipped for being superseded, and a window
    // the peek raised could stay in front with nobody to answer for it.
    parked.retain_mut(|(parked_intent, _)| {
        // The transfer is the point: an older click's restore is re-tagged to this intent, not
        // dropped. Dropping it here orphaned the restore the moment the older result was skipped
        // as superseded, and a failed newer validation then had nothing left to put back.
        if *parked_intent < intent {
            *parked_intent = intent;
        }
        true
    });
    parked.extend(restores.into_iter().map(|restore| (intent, restore)));
}

/// Take back the restores parked for `intent` (the click failed or its worker never ran).
fn unpark_restores(intent: u64) -> Vec<PeekRestore> {
    let mut parked = PARKED_RESTORES.lock().unwrap();
    let mut mine = Vec::new();
    let mut others = Vec::new();
    for (parked_intent, restore) in parked.drain(..) {
        if parked_intent == intent {
            mine.push(restore);
        } else {
            others.push((parked_intent, restore));
        }
    }
    *parked = others;
    let committed = CLICK_COMMITTED.load(Ordering::Acquire);
    if intent < committed {
        crate::e2e_state::record("dock_preview_peek_restore_superseded");
        return Vec::new();
    }
    mine
}

/// Drop every parked restore: a newer click has decided the front.
fn drop_parked_restores() {
    let dropped = PARKED_RESTORES.lock().map(|mut p| p.drain(..).count());
    if dropped.is_ok_and(|n| n > 0) {
        crate::e2e_state::record("dock_preview_peek_restore_superseded");
    }
}

/// Pause the peek for an explicit click, returning what a failed click has to put back.
///
/// `restore_peek` would immediately hand the front to the origin, which is exactly what an explicit
/// click must not do on its way to the window the user picked. So the peek is taken apart WITHOUT
/// building that request: the model is cleared, the origin is moved out, and anything already queued
/// is taken off the queue and handed back to the caller. A successful click drops it; a failed one
/// requeues it, so the front the peek took still has an owner.
fn pause_peek_for_click() -> Vec<PeekRestore> {
    let mut paused: Vec<PeekRestore> = {
        let mut queue = PEEK_RESTORES_READY.lock().unwrap();
        std::mem::take(&mut *queue)
    };
    if let Ok(mut slot) = PEEK.lock() {
        let state = &mut *slot;
        if let Some(target) = state.model.forget() {
            // The peek was up: its own restore is what a failed click owes the origin.
            if let Some(origin) = state.origin.take() {
                paused.push(PeekRestore {
                    tried_in_this_callback: false,
                    peeked: target,
                    origin: origin.pid,
                    focused_window: origin.focused_window,
                    underlay: origin.underlay,
                    underlay_started_at: None,
                    underlay_observed_at: None,
                    underlay_settled_at: None,
                    target_was_front: state.target_was_front,
                    handoff_from: state.handoff_from,
                    target_raise_generation: state.target_raise_generation,
                    requested_at: Instant::now(),
                });
            }
        }
        state.origin = None;
        state.armed_at = None;
        state.raising = None;
        state.target_was_front = false;
        state.target_raise_generation = None;
        state.target_raise_started_at = None;
        state.handoff_from = None;
        state.retarget_blocked = None;
        state.model.clear();
    }
    PEEK_GENERATION.fetch_add(1, Ordering::AcqRel);
    PEEK_RAISES_READY.lock().unwrap().clear();
    if !paused.is_empty() {
        log_debug!(
            "[dock-preview] peek paused for a click: {} restore(s) parked",
            paused.len()
        );
        crate::e2e_state::record("dock_preview_peek_paused");
    }
    paused
}

/// Park the restores a click suspended, tagged with that click's intent. Ownership stays on the main
/// thread, so `stop()` can still see them; the worker only reports whether the click validated.
fn park_paused_for(intent: u64, paused: Vec<PeekRestore>) {
    park_restores(intent, paused);
}

/// Put a paused restore back after the click it was paused for did not happen.
fn requeue_paused_restores(paused: Vec<PeekRestore>) {
    if paused.is_empty() {
        return;
    }
    let now = Instant::now();
    let mut queue = PEEK_RESTORES_READY.lock().unwrap();
    queue.extend(paused.into_iter().map(|mut restore| {
        // The pause is this feature's own bookkeeping, not the user waiting: the request keeps the
        // rest of its window from now, so a slow validation cannot expire it on the way through.
        restore.requested_at = now;
        restore
    }));
    drop(queue);
    // Whatever woke this (a failed click, a stale result) may have happened while the feature was
    // being turned off: in that state nothing else drives the queue, so the bounded schedule takes it.
    if !is_enabled() {
        schedule_peek_restore_settle();
    }
}

/// Remove requests whose window has closed. They are not queries: nothing reads the front for them.
fn expire_stale_restores() {
    let now = Instant::now();
    if let Ok(mut queue) = PEEK_RESTORES_READY.lock() {
        let before = queue.len();
        queue.retain(|restore| {
            restore.underlay_started_at.is_some() || now <= restore_deadline(restore)
        });
        if queue.len() != before {
            log_debug!(
                "[dock-preview] {} expired peek restore(s) cleaned up",
                before - queue.len()
            );
        }
    }
}

/// Drop restores that have not been performed yet, because something newer decided the front.
///
/// A restore is only ever performed while the peeked application still holds the front, but that
/// test cannot tell "our peek still owns it" from "the user just chose this application". When the
/// user chooses explicitly -- a card click, the switcher, another window -- the pending undo is
/// obsolete and must not run later.
fn supersede_pending_restores(why: &str) {
    // A successful click retires everything older, including restores parked by an earlier click
    // whose validation is still in flight.
    CLICK_COMMITTED.fetch_max(CLICK_INTENT.load(Ordering::Acquire), Ordering::AcqRel);
    drop_parked_restores();
    let dropped = {
        let mut queue = PEEK_RESTORES_READY.lock().unwrap();
        std::mem::take(&mut *queue).len()
    };
    if dropped > 0 {
        log_debug!("[dock-preview] {dropped} pending peek restore(s) dropped: {why}");
        crate::e2e_state::record("dock_preview_peek_restore_superseded");
    }
}

/// Give the front back to the application the peek took it from.
fn restore_peek() {
    let (target, origin, target_was_front, handoff_from, target_raise_generation) = {
        let Ok(mut slot) = PEEK.lock() else {
            return;
        };
        let state = &mut *slot;
        let target = state.model.forget();
        let target_was_front = state.target_was_front;
        let handoff_from = state.handoff_from;
        let target_raise_generation = state.target_raise_generation;
        state.target_was_front = false;
        state.target_raise_generation = None;
        state.target_raise_started_at = None;
        state.handoff_from = None;
        state.retarget_blocked = None;
        let origin = state.origin.take();
        state.armed_at = None;
        state.raising = None;
        (
            target,
            origin,
            target_was_front,
            handoff_from,
            target_raise_generation,
        )
    };
    let Some(target) = target else {
        return;
    };
    let Some(origin) = origin else {
        log_debug!(
            "[dock-preview] peek pid={} wid={} dropped without a restore",
            target.pid,
            target.wid
        );
        return;
    };
    PEEK_RESTORES_READY.lock().unwrap().push(PeekRestore {
        tried_in_this_callback: false,
        peeked: target,
        origin: origin.pid,
        focused_window: origin.focused_window,
        underlay: origin.underlay,
        underlay_started_at: None,
        underlay_observed_at: None,
        underlay_settled_at: None,
        target_was_front,
        handoff_from,
        target_raise_generation,
        requested_at: Instant::now(),
    });
    // A queued hop is lost when the run loop is busy or the controller is not up yet (an early quit,
    // a shutdown): the restore is the one step of this feature that must not depend on a delivery.
    // Performing it here, synchronously, is the same main-thread call the drain would make.
    if is_main_thread() {
        drain_peek_restores();
    } else {
        post_event_to_main();
    }
}

/// Whether the caller is on the AppKit main thread. The peek's teardown can be reached from a
/// notification that arrives on another thread, and the restore is main-thread work.
fn is_main_thread() -> bool {
    unsafe {
        let main: bool = msg_send![class!(NSThread), isMainThread];
        main
    }
}

/// Hold the card under the pointer after the user's own switch ended a peek.
///
/// Every "the user went somewhere themselves" exit goes through this, whether the peek was up, a
/// raise was in flight, or the card was only armed. Without it the next tick armed the same card
/// again and took the front back from the application the user had just chosen -- and the in-flight
/// case had no card to hold at all, because the arm was cleared when the worker started.
fn hold_peek_card(reason: ClearReason) {
    let (was_raising, restore_failed_handoff) = PEEK
        .lock()
        .map(|slot| {
            (
                slot.raising.is_some(),
                reason == ClearReason::TargetGone
                    && slot.handoff_from.is_some()
                    && !slot.target_was_front,
            )
        })
        .unwrap_or((false, false));
    if restore_failed_handoff {
        // A replacement that disappears before arriving does not erase the previous preview's
        // debt: queue the restore so the exact handoff focus decides whether it may proceed.
        restore_peek();
    } else {
        forget_peek(reason);
    }
    if let Some((pid, wid)) =
        panel::peek_body_index(panel::current_pointer_zone()).and_then(panel::window_at_index)
    {
        hold_card(PeekTarget { pid, wid });
    }
    log_debug!(
        "[dock-preview] peek ended by the user ({reason:?}) raising={was_raising}; the hovered card is held"
    );
}

/// Put one card on hold until the pointer leaves it.
fn hold_card(target: PeekTarget) {
    if let Ok(mut slot) = PEEK.lock() {
        slot.model.hold(target);
        slot.armed_at = None;
        slot.origin = None;
        slot.raising = None;
        slot.target_was_front = false;
        slot.target_raise_generation = None;
        slot.target_raise_started_at = None;
        slot.handoff_from = None;
        slot.retarget_blocked = None;
    }
}

/// Forget a peek that is up without restoring it.
fn forget_peek(reason: ClearReason) {
    let Ok(mut slot) = PEEK.lock() else {
        return;
    };
    let state = &mut *slot;
    if let Some(target) = state.model.forget() {
        log_debug!(
            "[dock-preview] peek forgotten pid={} wid={} reason={reason:?}",
            target.pid,
            target.wid
        );
        crate::e2e_state::record("dock_preview_peek_forget");
    }
    state.armed_at = None;
    state.origin = None;
    state.raising = None;
    state.target_was_front = false;
    state.target_raise_generation = None;
    state.target_raise_started_at = None;
    state.handoff_from = None;
    state.retarget_blocked = None;
}

/// Perform the restores the tick asked for. Main thread only, and deliberately the same call the
/// peek itself uses: fronting the origin application and landing the window it was showing.
fn drain_peek_restores() {
    drain_peek_restores_inner(0);
}

/// `retries` counts the requeue rounds made INSIDE this drain. Each requeued request is retried once
/// per call; a caller with a long bounded frame (the panel teardown) may ask for a few rounds so a
/// restore whose front becomes readable a moment later still lands without waiting for a tick.
fn drain_peek_restores_inner(_max_rounds: usize) {
    // One pass, always: every request gets at most one Accessibility attempt per callback. Requests
    // that could not be read are re-queued and retried by the tick or the settle schedule, never in a
    // loop on the caller's thread.
    PEEK_RESTORE_DRAINING.store(true, Ordering::Release);
    drain_peek_restores_once();
    PEEK_RESTORE_DRAINING.store(false, Ordering::Release);
}

/// The deadline for one restore. Before the intermediate underlay switch it is the original retry
/// window; once that switch has been issued, the switch itself owns a shorter bounded finish so a
/// request cannot be stranded by the original clock having almost expired.
fn restore_deadline(restore: &PeekRestore) -> Instant {
    restore.underlay_started_at.map_or_else(
        || restore.requested_at + peek::RESTORE_RETRY_WINDOW,
        |started| started + UNDERLAY_ACTIVATION_WAIT + Duration::from_millis(120),
    )
}

/// One pass over the queue. Returns whether anything was requeued.
fn drain_peek_restores_once() -> bool {
    let restores: Vec<PeekRestore> = {
        let mut queue = PEEK_RESTORES_READY.lock().unwrap();
        std::mem::take(&mut *queue)
    };
    let mut requeued: Vec<PeekRestore> = Vec::new();
    for mut restore in restores {
        if !restore.target_was_front
            && restore
                .target_raise_generation
                .is_some_and(crate::window_collector::raise_delivery_observed)
        {
            // Delivery can arrive after the pointer left and the request was queued. Latch it here
            // too: origin focus after that fact is the user's own switch back, never activation
            // still in flight.
            restore.target_was_front = true;
            restore.handoff_from = None;
        }
        let moved_to_window = restore
            .target_raise_generation
            .and_then(crate::window_collector::raise_delivery_moved_to_window);
        let underlay_target_returned = restore.underlay_started_at.is_some_and(|started_at| {
            restore.underlay.is_some_and(|underlay| {
                restore.target_raise_generation.is_some_and(|generation| {
                    crate::window_collector::raise_delivery_target_focused_after_window_since(
                        generation,
                        underlay.wid,
                        started_at,
                    )
                })
            })
        });
        let underlay_other_movement = restore.underlay_started_at.is_some_and(|started_at| {
            restore.underlay.is_some_and(|underlay| {
                restore.target_raise_generation.is_some_and(|generation| {
                    crate::window_collector::raise_delivery_moved_except_after(
                        generation,
                        underlay.wid,
                        started_at,
                    )
                })
            })
        });
        if underlay_target_returned || underlay_other_movement {
            log_debug!(
                "[dock-preview] peek restore abandoned: ordered focus evidence shows user ownership after the underlay move"
            );
            crate::e2e_state::record("dock_preview_peek_restore_skipped");
            continue;
        }
        let underlay_move_is_internal = restore.underlay_started_at.is_some_and(|started_at| {
            restore.underlay.is_some_and(|underlay| {
                restore.target_raise_generation.is_some_and(|generation| {
                    crate::window_collector::raise_delivery_moved_to_includes_after(
                        generation,
                        underlay.wid,
                        started_at,
                    ) && !crate::window_collector::raise_delivery_moved_except_after(
                        generation,
                        underlay.wid,
                        started_at,
                    )
                })
            })
        });
        if moved_to_window.is_some() && !underlay_move_is_internal {
            // This fact is sticky across a later return to the target. It must also bypass the
            // settings-underlay fast path below: once the user took ownership, no restore branch
            // may pull the front back.
            log_debug!(
                "[dock-preview] peek restore abandoned: the user moved inside the peeked app pid={}",
                restore.peeked.pid
            );
            crate::e2e_state::record("dock_preview_peek_restore_skipped");
            continue;
        }
        if restore
            .target_raise_generation
            .is_some_and(|generation| !crate::window_collector::raise_intent_current(generation))
        {
            // A newer exact raise is already the current window-switch intent. Check before every
            // stage that can have a side effect, including the settings underlay's intermediate
            // AXRaise, not only before the final restore.
            log_debug!(
                "[dock-preview] peek restore abandoned: a newer raise superseded pid={} wid={}",
                restore.peeked.pid,
                restore.peeked.wid
            );
            crate::e2e_state::record("dock_preview_peek_restore_skipped");
            continue;
        }
        if !windows::process_is_running(restore.origin) {
            log_debug!(
                "[dock-preview] peek restore skipped: origin pid={} is gone",
                restore.origin
            );
            continue;
        }
        // The ownership sample is taken TWICE: before the Accessibility read, which decides whether
        // the focused window is worth asking for, and again after it, which is what the restore is
        // authorised by. The read itself is a synchronous round trip, and the user can switch
        // applications during it; authorising on the pre-read sample would then restore over the
        // application they switched to.
        // An expired request is dropped before the Accessibility read: its window has closed, and a
        // round trip on its behalf would only block the main thread for an answer nobody uses.
        if restore.underlay_started_at.is_none()
            && restore.handoff_from.is_none()
            && Instant::now() > restore_deadline(&restore)
        {
            log_debug!(
                "[dock-preview] peek restore expired before its read: pid={}",
                restore.peeked.pid
            );
            continue;
        }
        if restore.tried_in_this_callback {
            // Already attempted in this callback (the teardown drains once, but a request can come
            // back through this function twice): carry it to the next one without another AX read.
            restore.tried_in_this_callback = false;
            requeued.push(restore);
            continue;
        }
        // A settings-window origin is owed only while that exact window still exists visibly. If the
        // user closed settings during the peek, activating our now-accessory process would not put a
        // meaningful window back; dropping the restore is the safe answer.
        if restore.origin == std::process::id() as i32
            && restore.focused_window != crate::settings::visible_settings_window_cgwid()
        {
            log_debug!(
                "[dock-preview] peek restore skipped: the settings origin wid={:?} is gone",
                restore.focused_window
            );
            crate::e2e_state::record("dock_preview_peek_restore_skipped");
            continue;
        }
        let front_before = peek_frontmost();
        let focus_read_pid = match front_before {
            Frontmost::Other { pid, .. } if pid == restore.peeked.pid => Some(pid),
            Frontmost::Other { pid, .. }
                if restore
                    .handoff_from
                    .is_some_and(|handoff| handoff.pid == pid) =>
            {
                Some(pid)
            }
            _ => None,
        };
        let focused_from_front = focus_read_pid
            .and_then(|pid| unsafe { crate::window_collector::focused_window_cgwid(pid) });
        let front = match peek_frontmost() {
            Frontmost::Other { pid, .. } | Frontmost::Own { pid } => Some(peek::FrontNow {
                pid,
                focused_window: if Some(pid) == focus_read_pid {
                    focused_from_front
                } else {
                    None
                },
            }),
            Frontmost::Unknown => None,
        };
        if matches!(front, Some(peek::FrontNow { pid, .. }) if pid != restore.peeked.pid)
            && matches!(front_before, Frontmost::Other { pid, .. } if pid == restore.peeked.pid)
        {
            // The front changed hands while the Accessibility read ran: that is the user's switch,
            // and the restore must not undo it.
            log_debug!("[dock-preview] peek restore abandoned: the front changed during the read");
            crate::e2e_state::record("dock_preview_peek_restore_skipped");
            continue;
        }
        let own_pid = std::process::id() as i32;
        let underlay_start = restore
            .underlay
            .and_then(|underlay| crate::app_identity::proc_start_time_us(underlay.pid));
        let underlay_target = underlay_activation_target(
            restore.origin,
            own_pid,
            restore.peeked,
            restore.underlay,
            underlay_start,
        );
        // An underlay front-switch is the intentional intermediate step of a settings restore, not
        // a user switch to a third application. Once it is observed, the ordinary pid rule would
        // abandon the restore, so this stage is decided here instead.
        let mut proceed = false;
        if let Some((underlay_pid, underlay_wid)) = underlay_target {
            if let Some(started_at) = restore.underlay_started_at {
                let underlay_arrived = restore.underlay_observed_at.is_some()
                    || restore.target_raise_generation.is_some_and(|generation| {
                        crate::window_collector::raise_delivery_moved_to_includes_after(
                            generation,
                            underlay_wid,
                            started_at,
                        )
                    });
                let front_pid = front.map(|front| front.pid);
                if front_pid == Some(underlay_pid) {
                    let focused_underlay =
                        unsafe { crate::window_collector::focused_window_cgwid(underlay_pid) };
                    let front_after_focus = peek_frontmost();
                    let front_after_pid = match front_after_focus {
                        Frontmost::Other { pid, .. } | Frontmost::Own { pid } => Some(pid),
                        Frontmost::Unknown => None,
                    };
                    if front_after_pid != Some(underlay_pid) {
                        if front_after_pid.is_some() || Instant::now() > restore_deadline(&restore)
                        {
                            log_debug!(
                                "[dock-preview] peek restore abandoned: the front changed during the underlay focus read"
                            );
                            crate::e2e_state::record("dock_preview_peek_restore_skipped");
                            continue;
                        }
                        requeued.push(restore);
                        continue;
                    }
                    let phase_expired = Instant::now() > restore_deadline(&restore);
                    match focused_underlay {
                        Some(focused) if focused == underlay_wid => {
                            if restore.underlay_observed_at.is_none() {
                                restore.underlay_observed_at = Some(Instant::now());
                            }
                        }
                        Some(focused)
                            if underlay_pid == restore.peeked.pid
                                && focused == restore.peeked.wid =>
                        {
                            if underlay_arrived {
                                // U had already arrived, so focus back on the previewed sibling is
                                // the user's selection, not activation transit.
                                log_debug!(
                                    "[dock-preview] peek restore abandoned: the user returned to wid={} after underlay wid={} arrived",
                                    focused,
                                    underlay_wid
                                );
                                crate::e2e_state::record("dock_preview_peek_restore_skipped");
                                continue;
                            }
                            if !phase_expired {
                                requeued.push(restore);
                                continue;
                            }
                            proceed = true;
                        }
                        Some(focused) => {
                            log_debug!(
                                "[dock-preview] peek restore abandoned: the user selected wid={} in the underlay app instead of wid={}",
                                focused,
                                underlay_wid
                            );
                            crate::e2e_state::record("dock_preview_peek_restore_skipped");
                            continue;
                        }
                        None if !phase_expired => {
                            requeued.push(restore);
                            continue;
                        }
                        None => {
                            log_debug!(
                                "[dock-preview] peek restore abandoned: the underlay focus stayed unknown"
                            );
                            crate::e2e_state::record("dock_preview_peek_restore_skipped");
                            continue;
                        }
                    }
                    if !proceed {
                        if let Some(settled_at) = restore.underlay_settled_at {
                            if settled_at.elapsed() < Duration::from_millis(30) {
                                requeued.push(restore);
                                continue;
                            }
                            proceed = true;
                        } else {
                            // The first front-switch only makes the underlay application active. macOS
                            // does not let that activation reorder its window above the peeked
                            // application by itself (the same constraint that makes a peek a real
                            // activation); now that the application IS active, AXRaise is what repairs
                            // the physical window stack. The action is asynchronous inside the target,
                            // so settings is restored on the next short bounded pass rather than in the
                            // same burst.
                            let ax_raised = unsafe {
                                crate::window_collector::raise_cached_window_ax_now(
                                    underlay_pid,
                                    underlay_wid,
                                )
                            };
                            log_debug!(
                                "[dock-preview] peek restore underlay settled: pid={} wid={} ax={}",
                                underlay_pid,
                                underlay_wid,
                                ax_raised
                            );
                            let front_after_ax = match peek_frontmost() {
                                Frontmost::Other { pid, .. } | Frontmost::Own { pid } => Some(pid),
                                Frontmost::Unknown => None,
                            };
                            let focused_after_ax = unsafe {
                                crate::window_collector::focused_window_cgwid(underlay_pid)
                            };
                            let front_after_ax_focus = match peek_frontmost() {
                                Frontmost::Other { pid, .. } | Frontmost::Own { pid } => Some(pid),
                                Frontmost::Unknown => None,
                            };
                            if front_after_ax == Some(underlay_pid)
                                && front_after_ax_focus == Some(underlay_pid)
                                && focused_after_ax.is_none()
                                && !phase_expired
                            {
                                requeued.push(restore);
                                continue;
                            }
                            if front_after_ax != Some(underlay_pid)
                                || front_after_ax_focus != Some(underlay_pid)
                                || focused_after_ax != Some(underlay_wid)
                            {
                                log_debug!(
                                    "[dock-preview] peek restore abandoned: the exact underlay focus changed during the AXRaise"
                                );
                                crate::e2e_state::record("dock_preview_peek_restore_skipped");
                                continue;
                            }
                            if ax_raised {
                                restore.underlay_settled_at = Some(Instant::now());
                                requeued.push(restore);
                                continue;
                            }
                            if !phase_expired {
                                if let Some(underlay) = restore.underlay {
                                    prepare_underlay_ax_element(underlay);
                                }
                                requeued.push(restore);
                                continue;
                            }
                            proceed = true;
                        }
                    }
                } else if front_pid == Some(restore.peeked.pid)
                    && underlay_arrived
                    && matches!(
                        front,
                        Some(peek::FrontNow {
                            focused_window: Some(window),
                            ..
                        }) if window == restore.peeked.wid
                    )
                {
                    // This also covers the usual settings layout, where U belongs to another
                    // application: once U demonstrably arrived, the previewed window owning the
                    // front again is a user selection rather than activation transit.
                    log_debug!(
                        "[dock-preview] peek restore abandoned: the user returned to wid={} after underlay wid={} arrived",
                        restore.peeked.wid,
                        underlay_wid
                    );
                    crate::e2e_state::record("dock_preview_peek_restore_skipped");
                    continue;
                } else if started_at.elapsed() < UNDERLAY_ACTIVATION_WAIT
                    && (front.is_none() || front_pid == Some(restore.peeked.pid))
                {
                    requeued.push(restore);
                    continue;
                } else if started_at.elapsed() >= UNDERLAY_ACTIVATION_WAIT
                    && (front.is_none() || front_pid == Some(restore.peeked.pid))
                {
                    log_debug!(
                        "[dock-preview] peek restore underlay timed out: pid={} wid={}; finishing the settings restore",
                        underlay_pid,
                        restore.underlay.map(|underlay| underlay.wid).unwrap_or(0)
                    );
                    proceed = matches!(front, Some(peek::FrontNow { pid, focused_window: Some(wid) }) if pid == restore.peeked.pid && wid == restore.peeked.wid);
                }
            }
        }
        if !proceed {
            match peek::restore_step(
                restore.requested_at,
                Instant::now(),
                restore.peeked,
                restore.origin,
                restore.focused_window,
                peek::RestoreOwnership {
                    target_was_front: restore.target_was_front,
                    handoff_from: restore.handoff_from,
                    user_moved: moved_to_window.is_some() && !underlay_move_is_internal,
                },
                front,
            ) {
                peek::RestoreStep::Proceed => {}
                peek::RestoreStep::Retry => {
                    // The front could not be read, or the target activation is still in flight.
                    // Keep the request for the rest of its window instead of dropping it on one
                    // unreadable sample.
                    requeued.push(restore);
                    continue;
                }
                peek::RestoreStep::Abandon => {
                    log_debug!(
                        "[dock-preview] peek restore abandoned: pid={} wid={}",
                        restore.peeked.pid,
                        restore.peeked.wid
                    );
                    crate::e2e_state::record("dock_preview_peek_restore_skipped");
                    continue;
                }
            }
        }
        if let Some((underlay_pid, underlay_wid)) = underlay_target {
            if restore.underlay_started_at.is_none() {
                // Settings was put in front of this exact window before the transient peek. Front
                // it once more before restoring settings, so both the activation order and the
                // visual stack end as settings over the application the user came from. Settings
                // is restored only after this intermediate switch is observed; issuing both in the
                // same instant lets the second front-switch win before the first one is committed.
                if crate::window_collector::visible_ordinary_window_now(underlay_pid, underlay_wid)
                    == Some(true)
                {
                    // The timestamp belongs to the moment the internal raise is issued, not to
                    // the completion of its synchronous system calls: ordered focus events use it
                    // to separate a user move already in flight from this step's own arrival.
                    let underlay_raise_started_at = Instant::now();
                    let (slps, click) =
                        crate::window_collector::raise_window_fast(underlay_pid, underlay_wid);
                    log_debug!(
                        "[dock-preview] peek restore underlay -> pid={} wid={} slps={} click={} fallback=false",
                        underlay_pid,
                        underlay_wid,
                        slps,
                        click
                    );
                    if slps && click {
                        restore.underlay_started_at = Some(underlay_raise_started_at);
                        requeued.push(restore);
                        continue;
                    }
                } else {
                    log_debug!(
                        "[dock-preview] peek restore underlay skipped: pid={} wid={} is no longer visible",
                        underlay_pid,
                        underlay_wid
                    );
                }
            }
        }
        log_debug!(
            "[dock-preview] peek restore -> pid={} wid={:?}",
            restore.origin,
            restore.focused_window
        );
        LAST_RESTORE_EXPECTED_WID.store(
            restore.focused_window.unwrap_or(0) as u64,
            Ordering::Release,
        );
        match restore.focused_window {
            // The origin's own focused window, when it was readable: the switch lands that window
            // rather than whichever one of the application's windows comes up first.
            Some(wid) => {
                let generation =
                    crate::overlay::activate_and_raise(restore.origin, wid, false, false);
                if restore.handoff_from.is_some() && generation != 0 {
                    *HANDOFF_RESTORE_RAISE.lock().unwrap() = Some((generation, Instant::now()));
                }
            }
            None => {
                // Application-only activation cannot allocate an exact-window generation of its
                // own. It is still a newer user-facing intent, so retire any delayed retarget AX
                // backstop explicitly instead of letting it fire after this restore.
                crate::window_collector::supersede_raise_intent();
                crate::window_collector::activate_pid(restore.origin);
            }
        }
        PEEK_RESTORES.fetch_add(1, Ordering::Relaxed);
        crate::e2e_state::record("dock_preview_peek_restore");
    }
    if requeued.is_empty() {
        return false;
    }
    {
        let mut queue = PEEK_RESTORES_READY.lock().unwrap();
        queue.extend(requeued);
    }
    true
    // NOT `post_event_to_main()`: the pump clears its coalescing flag on entry and drains this queue
    // again immediately, so an unreadable front would spin the main thread. The 50ms tick drains it
    // too, and `RESTORE_RETRY_WINDOW` bounds how long that can go on.
}

fn hide_panel_with_open_invalidation(invalidate_open: bool) {
    let was_visible = panel::is_visible();
    // A peek whose panel is gone has no card left to return to: give the front back before the
    // panel and its state disappear. The hold is then dropped as well -- it describes a card of a
    // panel that is about to be rebuilt, and carrying it into the next session would leave a card
    // quiet for a reason the user can no longer see.
    restore_peek();
    peek_session_reset();
    stop_dock_reveal_keeper();
    panel::hide();
    panel::flush_records();
    *CLOSE_PHASE.lock().unwrap() = None;
    *CURRENT_APP.lock().unwrap() = None;
    DEV_PANEL_PINNED.store(false, Ordering::Release);
    if invalidate_open {
        PENDING_OPEN.lock().unwrap().take();
        REQUEST.fetch_add(1, Ordering::AcqRel);
    }
    // The press latch is not cleared here: hide_panel also runs for a queued notification that can
    // predate the press, and the tick's pointer sample is what releases the latch.
    // Invalidate every capture request the closed panel queued: a hidden preview must not keep
    // capturing windows for a panel that no longer exists.
    crate::thumbnail::begin_dock_capture_epoch();
    if was_visible {
        crate::e2e_state::record("dock_preview_hide");
    }
}

fn hide_panel() {
    hide_panel_with_open_invalidation(true);
}

/// Hide the panel without retiring the hover that is meant to replace it. Departure and close-commit
/// hides use this: the replacement's own selection/pointer validation decides whether it is still alive.
fn hide_panel_preserving_open() {
    hide_panel_with_open_invalidation(false);
}

/// Hide the empty panel left behind by a close commit. This is not a departure or a Dock press:
/// the pointer may already rest on the next tile, whose pending open or in-flight collection stays
/// valid and must not be cancelled merely because the previous panel became empty.
fn hide_panel_after_close_commit() {
    hide_panel_preserving_open();
}

/// Synthetic entries for the development entries: the window ids are distinct and non-zero so a
/// scenario can tell one row from another, but nothing behind them exists, so a click on one is
/// refused by the identity check exactly like a stale real target.
pub(crate) fn synthetic_windows(titles: &[&str]) -> Vec<windows::PreviewWindow> {
    let pid = std::process::id() as i32;
    titles
        .iter()
        .enumerate()
        .map(|(index, title)| windows::PreviewWindow {
            pid,
            wid: 900_001 + index as u32,
            title: (*title).to_string(),
            minimized: false,
            app_hidden: false,
            other_desktop: false,
            active: index == 0,
            aspect: Some(1.6),
            may_capture: false,
        })
        .collect()
}

/// Development entry: show the panel for an explicit window list, so the list layout and its
/// scrolling can be driven without an app that happens to have that many windows.
pub(crate) fn dev_show_windows(titles: &[&str], edge: DockEdge) -> bool {
    if !is_enabled() {
        return false;
    }
    let screen = primary_screen_bounds_cg();
    // The smoke CONSTRUCTS the budget it needs instead of depending on the display: the tile sits
    // on the visible frame's bottom edge, and that frame is exactly the requested room tall and
    // wide, so the layout's budget is the requested room (minus its own margin). A real run uses
    // the display's own visible frame.
    let visible = match SMOKE_ROOM_H.load(Ordering::Acquire) {
        true => {
            let room = |slot: &Mutex<Option<f64>>, name: &str, fallback: f64| {
                slot.lock()
                    .ok()
                    .and_then(|room| *room)
                    .or_else(|| {
                        crate::dev_flags::value(name)
                            .and_then(|value| value.trim().parse::<f64>().ok())
                            .filter(|room| room.is_finite() && *room > 0.0)
                    })
                    .unwrap_or(fallback)
            };
            // The flags state the BUDGET, which is what reaches the layout: a bottom Dock measures
            // from the tile's top edge to the visible frame's top and subtracts `PANEL_MARGIN` ONCE.
            // The frame therefore ends at the tile's top edge, not `PANEL_MARGIN` above it, and the
            // height is the budget plus that single margin -- adding it twice left the viewport 8pt
            // taller than the two rows the case claims.
            let room_h = room(&CASE_ROOM_H, "smoke-dock-room-h", 400.0);
            // A card row needs `CARD_H` plus its padding; a narrower fallback would make the
            // horizontal case impossible to construct on any display.
            let room_w = room(
                &CASE_ROOM_W,
                "smoke-dock-room-w",
                layout::CARD_W + layout::PANEL_PAD * 4.0,
            );
            // Height and width compensate DIFFERENTLY, because `space_budget` measures them
            // differently: a bottom Dock measures width across the screen (a margin on each side)
            // and height from the tile's top edge (one margin, where the frame ends).
            Rect::new(
                screen.x,
                screen.y,
                (room_w + layout::PANEL_MARGIN * 2.0).min(screen.w),
                (room_h + layout::PANEL_MARGIN).min(screen.h),
            )
        }
        false => visible_frame_of(screen),
    };
    // The controlled room is measured to the tile's TOP edge, which is what the layout budget
    // measures: the anchor's own height hangs below that edge.
    let bottom = visible.max_y();
    let anchor = match edge {
        DockEdge::Bottom => Rect::new(screen.x + screen.w / 2.0 - 22.0, bottom, 44.0, 56.0),
        DockEdge::Top => Rect::new(screen.x + screen.w / 2.0 - 22.0, screen.y, 44.0, 56.0),
        DockEdge::Left => Rect::new(screen.x, screen.y + screen.h / 2.0 - 22.0, 56.0, 44.0),
        DockEdge::Right => Rect::new(
            screen.max_x() - 56.0,
            screen.y + screen.h / 2.0 - 22.0,
            56.0,
            44.0,
        ),
    };
    let pid = std::process::id() as i32;
    let request = REQUEST.fetch_add(1, Ordering::AcqRel) + 1;
    let ticket = crate::thumbnail::begin_dock_capture_epoch();
    let shown = panel::show(
        panel::PanelRequest {
            pid,
            thumbnail_generation: crate::thumbnail::pid_generation_now(pid),
            bundle: String::new(),
            identity_key: String::new(),
            process_start_time_us: None,
            windows: synthetic_windows(titles),
            anchor,
            edge,
            visible,
        },
        request,
        ticket,
    );
    if shown {
        *CURRENT_APP.lock().unwrap() = Some(CurrentApp {
            pid,
            identity_key: String::new(),
            process_start_time_us: None,
            hit: tile_hit(anchor, edge),
            request,
        });
        *CLOSE_PHASE.lock().unwrap() = None;
        DEV_PANEL_PINNED.store(true, Ordering::Release);
    }
    shown
}

/// Development entry: show the panel with a synthetic window list, so the panel's own views and
/// geometry can be asserted without depending on which app happens to have windows. The cards
/// carry no real window ids; this path is presentation-only and no click is driven through it.
pub(crate) fn dev_show_synthetic(titles: &[&str]) -> bool {
    if !is_enabled() {
        return false;
    }
    let screen = primary_screen_bounds_cg();
    let visible = visible_frame_of(screen);
    let anchor = Rect::new(
        screen.x + screen.w / 2.0 - 22.0,
        screen.max_y() - 60.0,
        44.0,
        56.0,
    );
    let pid = std::process::id() as i32;
    let windows = synthetic_windows(titles);
    let request = REQUEST.fetch_add(1, Ordering::AcqRel) + 1;
    let ticket = crate::thumbnail::begin_dock_capture_epoch();
    let app = CurrentApp {
        pid,
        identity_key: String::new(),
        process_start_time_us: None,
        hit: tile_hit(anchor, DockEdge::Bottom),
        request,
    };
    let shown = panel::show(
        panel::PanelRequest {
            pid,
            thumbnail_generation: crate::thumbnail::pid_generation_now(pid),
            bundle: String::new(),
            identity_key: String::new(),
            process_start_time_us: None,
            windows,
            anchor,
            edge: DockEdge::Bottom,
            visible,
        },
        request,
        ticket,
    );
    if shown {
        *CURRENT_APP.lock().unwrap() = Some(app);
        *CLOSE_PHASE.lock().unwrap() = None;
        DEV_PANEL_PINNED.store(true, Ordering::Release);
    }
    shown
}

/// Development entry: show the panel for a bundle id or PID without a real hover.
pub(crate) fn dev_show(target: &str) {
    if !is_enabled() {
        log_info!("[dock-preview] --show-dock-preview ignored: the feature is off");
        return;
    }
    let resolved = if let Ok(pid) = target.parse::<i32>() {
        running_pid(pid).map(|pid| (pid, bundle_for_pid(pid)))
    } else {
        running_pid_for_bundle(target).map(|pid| (pid, Some(target.to_string())))
    };
    let Some((pid, bundle)) = resolved else {
        log_info!("[dock-preview] --show-dock-preview: no running app for {target}");
        return;
    };
    let bundle = bundle.unwrap_or_default();
    let dock = *DOCK_STATE.lock().unwrap();
    let anchor = dock
        .list
        .map(|list| Rect::new(list.x + list.w / 2.0 - 22.0, list.y - 56.0, 44.0, 56.0))
        .unwrap_or(Rect::new(700.0, 820.0, 44.0, 56.0));
    let edge = dock.edge.unwrap_or(DockEdge::Bottom);
    let screen = dock.screen.unwrap_or_else(primary_screen_bounds_cg);
    let visible = visible_frame_of(screen);
    let request = REQUEST.fetch_add(1, Ordering::AcqRel) + 1;
    *COLLECT_CONTEXT.lock().unwrap() = Some(CollectContext {
        request,
        bundle: bundle.clone(),
        hit: tile_hit(anchor, edge),
        visible,
        dev: true,
        pid,
    });
    spawn_collector(request, pid, bundle);
}

/// The `dock_preview` section of `--e2e-state`: the panel facts plus the Dock's tile list, so a
/// scenario can move the real pointer onto a known tile and then click a card.
pub(crate) fn e2e_json() -> String {
    let dock = crate::dock_preview::observer::current_snapshot();
    let items: Vec<String> = dock
        .items
        .iter()
        .map(|(bundle, rect)| {
            format!(
                "{{\"bundle\": {}, \"frame\": {{\"x\": {:.1}, \"y\": {:.1}, \"w\": {:.1}, \"h\": {:.1}}}}}",
                json_string(bundle),
                rect.x,
                rect.y,
                rect.w,
                rect.h
            )
        })
        .collect();
    let rect_json = |rect: Rect| {
        format!(
            "{{\"x\": {:.1}, \"y\": {:.1}, \"w\": {:.1}, \"h\": {:.1}}}",
            rect.x, rect.y, rect.w, rect.h
        )
    };
    let dock_json = format!(
        "{{\"enabled\": {}, \"revealed\": {}, \"edge\": {}, \"list\": {}, \"screen\": {}, \"items\": [{}]}}",
        is_enabled(),
        dock.revealed,
        dock.edge
            .map(|edge| json_string(edge.name()))
            .unwrap_or_else(|| "null".to_string()),
        dock.list
            .map(rect_json)
            .unwrap_or_else(|| "null".to_string()),
        dock.screen
            .map(rect_json)
            .unwrap_or_else(|| "null".to_string()),
        items.join(", ")
    );
    let preview = crate::dock_preview::panel::e2e_json();
    // Monotonic, so a scenario asserts a delta across its injected press instead of reading a
    // single event name that the next write would overwrite.
    let press_dismissals = PRESS_DISMISSALS.load(Ordering::Relaxed);
    let preview_opens = PREVIEW_OPENS.load(Ordering::Relaxed);
    // The peek, as a scenario reads it: the two monotonic counters (a raise without its restore is
    // the failure this feature is judged on), what is armed or up right now, and the front the peek
    // will give back.
    let (peek_armed, peeked, peek_origin) = PEEK
        .lock()
        .map(|slot| {
            (
                slot.model.armed(),
                slot.model.peeked(),
                slot.origin.as_ref().map(|origin| origin.pid),
            )
        })
        .unwrap_or((None, None, None));
    let front_pid_before = crate::ffi::frontmost_app_info().1;
    let focused_read = if front_pid_before > 0 {
        unsafe { crate::window_collector::focused_window_cgwid(front_pid_before) }
    } else {
        None
    };
    let front_pid_after = crate::ffi::frontmost_app_info().1;
    let focus_pair_consistent = front_pid_before == front_pid_after && front_pid_before > 0;
    let front_focused_wid = if focus_pair_consistent {
        focused_read.unwrap_or(0)
    } else {
        0
    };
    let peek_json = format!(
        "{{\"enabled\": {}, \"armed\": {}, \"peeked\": {}, \"origin\": {}, \"raises\": {}, \"restores\": {}, \"pressed\": {}, \"restore_expected_wid\": {}, \"front_focused_pid\": {}, \"front_focused_wid\": {}}}",
        peek_is_enabled(),
        peek_armed.map_or("null".to_string(), json_target),
        peeked.map_or("null".to_string(), json_target),
        peek_origin.map_or("null".to_string(), |pid| pid.to_string()),
        PEEK_RAISES.load(Ordering::Relaxed),
        PEEK_RESTORES.load(Ordering::Relaxed),
        PEEK_PRESSED.load(Ordering::Relaxed),
        LAST_RESTORE_EXPECTED_WID.load(Ordering::Relaxed),
        if focus_pair_consistent { front_pid_before as u64 } else { 0 },
        u64::from(front_focused_wid),
    );
    if preview == "null" {
        format!(
            "{{\"visible\": false, \"dock\": {dock_json}, \"press_dismissals\": {press_dismissals}, \"preview_opens\": {preview_opens}, \"peek\": {peek_json}}}"
        )
    } else {
        format!(
            "{{\"panel\": {preview}, \"dock\": {dock_json}, \"press_dismissals\": {press_dismissals}, \"preview_opens\": {preview_opens}, \"peek\": {peek_json}}}"
        )
    }
}

// ---------------------------------------------------------------------------------------------
// Main-thread event pump
// ---------------------------------------------------------------------------------------------

fn post_event_to_main() {
    if EVENT_POSTED.swap(true, Ordering::AcqRel) {
        return;
    }
    crate::callback_guard::void("dock_preview_post", || unsafe {
        let target = controller_target();
        let _: () = msg_send![
            target,
            performSelectorOnMainThread: sel!(dockPreviewEvent:),
            withObject: std::ptr::null::<AnyObject>(),
            waitUntilDone: false
        ];
    });
}

extern "C" fn on_event(_self: *mut AnyObject, _cmd: objc2::runtime::Sel, _arg: *mut AnyObject) {
    crate::callback_guard::void("dock_preview_event", || {
        EVENT_POSTED.store(false, Ordering::Release);
        // The press is handled before the queued results: it happened first, and the dismissal it
        // recorded must be able to reject a collector result from the same turn.
        let press_session = DOCK_CLICK_PENDING.swap(0, Ordering::AcqRel);
        if press_session != 0 {
            dismiss_for_dock_click(press_session);
        }
        drain_events();
        crate::e2e_state::drain_worker_records();
        drain_click_candidates();
        drain_results();
        drain_close_results();
        drain_activate_results();
        drain_peek_raises();
        drain_peek_restores();
    });
}

extern "C" fn on_tick(_self: *mut AnyObject, _cmd: objc2::runtime::Sel, _timer: *mut AnyObject) {
    crate::callback_guard::void("dock_preview_tick", || {
        // Safety net for a press whose main-thread hop was lost: the tick already runs at the
        // feature's 50ms cadence, so the dismissal cannot be missed entirely.
        let press_session = DOCK_CLICK_PENDING.swap(0, Ordering::AcqRel);
        if press_session != 0 {
            dismiss_for_dock_click(press_session);
        }
        crate::e2e_state::drain_worker_records();
        drain_click_candidates();
        if is_enabled() {
            tick();
        }
    });
}

fn drain_events() {
    let events: Vec<DockEvent> = {
        let mut queue = EVENTS.lock().unwrap();
        std::mem::take(&mut *queue)
    };
    for event in events {
        handle_event(event);
    }
}

fn handle_event(event: DockEvent) {
    if !decisions::event_is_current(event.session, SESSION.load(Ordering::Acquire)) {
        return;
    }
    {
        let mut state = DOCK_STATE.lock().unwrap();
        state.list = event.list_frame;
        if event.list_frame.is_some() {
            state.list_at = Some(event.sampled_at);
        }
        state.screen = event.screen_frame;
        state.revealed = event.revealed;
        state.edge = match (event.list_frame, event.screen_frame) {
            (Some(list), Some(screen)) => layout::dock_edge_from_frames(list, screen),
            _ => state.edge,
        };
    }
    if let Selection::App {
        pid, bundle, icon, ..
    } = &event.selection
    {
        // The hover that opens a preview: the app the Dock reports and the tile it names, with the
        // pointer the open decision will compare against it.
        if let Some(pointer) = pointer_in_cg() {
            log_debug!(
                "[dock-preview] Dock selection: pid={pid} bundle={bundle} tile={icon:?} pointer={pointer:?} inside={}",
                icon.contains(pointer)
            );
        }
    }
    let selection_pid = match &event.selection {
        Selection::App { pid, .. } => Some(*pid),
        Selection::NonApp | Selection::None => None,
    };
    *DOCK_SELECTION.lock().unwrap() = selection_pid.map(|pid| (pid, event.revealed));
    // Leaving the tile cancels a preview that has not opened yet; the panel's own close grace
    // still decides what happens to one that is already on screen.
    let pending_stale = {
        let pending = PENDING_OPEN.lock().unwrap();
        match (pending.as_ref(), selection_pid) {
            (Some(open), Some(pid)) => open.pid != pid,
            (Some(_), None) => true,
            (None, _) => false,
        }
    };
    if pending_stale {
        PENDING_OPEN.lock().unwrap().take();
    }
    match event.selection {
        Selection::App {
            pid,
            bundle,
            icon,
            edge,
            ..
        } => {
            if pid == std::process::id() as i32 {
                return;
            }
            let hit = tile_hit(icon, edge);
            let hit_tile = hit.lane;
            if other_panel_visible() {
                hide_panel();
                return;
            }
            // A sample that *started* after the press describes a position the pointer has taken
            // since then: if it is not the pressed tile, the press can no longer explain an open. A
            // sample that started before the press may reach the queue afterwards and still carry
            // an older selection, so it must not clear it.
            {
                let mut press = DOCK_PRESS.lock().unwrap();
                if press.is_some_and(|press| {
                    event.sampled_at > press.at && !hit_tile.contains(press.point)
                }) {
                    *press = None;
                }
            }
            // The press that dismissed this tile also keeps it dismissed: the pointer is still on
            // the icon, and the Dock keeps reporting it as selected, so a notification (or its own
            // forced re-read) must not re-open what the press just closed.
            if decisions::dismissed_tile_suppresses(current_dismissed_tile(), pid, pointer_in_cg())
            {
                return;
            }
            // Same app: keep the panel and follow the tile's current rectangle.
            let current_pid = CURRENT_APP.lock().unwrap().as_ref().map(|app| app.pid);
            if panel::is_visible()
                && decisions::switch_decision(current_pid, pid) == SwitchDecision::Keep
            {
                if let Some(visible) = event.screen_frame.map(visible_frame_of) {
                    if !panel::update_anchor(icon, edge, visible) {
                        // The tile moved somewhere the panel no longer fits: hide it instead of
                        // leaving a stale frame behind.
                        log_debug!("[dock-preview] tile moved past the room the panel needs");
                        hide_panel();
                        return;
                    }
                    update_dock_reveal_keeper(icon, edge);
                    if let Some(app) = CURRENT_APP.lock().unwrap().as_mut() {
                        app.hit = hit;
                        app.request = REQUEST.load(Ordering::Acquire);
                    }
                }
                return;
            }
            let same_pending = {
                let pending = PENDING_OPEN.lock().unwrap();
                pending.as_ref().map(|open| open.pid) == Some(pid)
            };
            if same_pending {
                let mut pending = PENDING_OPEN.lock().unwrap();
                if let Some(pending) = pending.as_mut() {
                    pending.hit = hit;
                }
                return;
            }
            // The press that produced this notification may have been handled first, when there was
            // nothing to dismiss yet: the point it carried is what ties the two together. The match
            // and the consumption happen under one lock, so a press the watcher writes in between
            // cannot be dropped unseen.
            let suppressed = {
                let mut press = DOCK_PRESS.lock().unwrap();
                let snapshot = press.map(|press| (press.session, press.at, press.point));
                if decisions::press_suppresses_open(
                    snapshot,
                    SESSION.load(Ordering::Acquire),
                    hit_tile,
                    Instant::now(),
                ) {
                    *press = None;
                    true
                } else {
                    false
                }
            };
            if suppressed {
                log_debug!("[dock-preview] open suppressed: this tile was just pressed");
                *DISMISSED_TILE.lock().unwrap() = Some((pid, hit));
                return;
            }
            // A panel already on screen is NOT cut away here: brushing a running neighbour tile
            // on the way to the cards reaches this same path, and hiding first made every such
            // crossing flash the preview away. The panel stays until the replacement is ready to
            // take over inside the same window (`panel::show` rebuilds in place), and the close
            // grace remains the one judge of a real departure.
            if !panel::is_visible() {
                hide_panel();
            }
            // A press can land inside the open delay, when no panel exists yet: the watcher has to
            // be listening before the panel is, or that press would show a preview afterwards.
            start_dock_click_watcher();
            let request = REQUEST.fetch_add(1, Ordering::AcqRel) + 1;
            *PENDING_OPEN.lock().unwrap() = Some(PendingOpen {
                at: Instant::now() + decisions::OPEN_DELAY,
                pid,
                bundle,
                hit,
                request,
                deferred: false,
            });
        }
        // A non-application tile or no tile: the panel's close timer decides using the real
        // pointer, so a Dock that hides under a card does not dismiss it. `Selection::None` also
        // covers a failed selection read and a teardown, so it is not evidence that the pointer
        // left; the press and the latch are released by the tick's pointer sample.
        Selection::NonApp | Selection::None => {}
    }
}

fn visible_frame_of(screen: Rect) -> Rect {
    // The menu bar is the only reserved band the preview has to respect: the Dock either hides
    // itself or is already excluded by the anchor's edge.
    let visible = Rect::new(
        screen.x,
        screen.y + 24.0,
        screen.w,
        (screen.h - 24.0).max(1.0),
    );
    // `--smoke-dock-room-h=<pt>` shrinks the room ABOVE a bottom tile so a scrolling case can be
    // CONSTRUCTED instead of hoped for (a full-height screen fits every window list a test can
    // reasonably open). It is read only while a smoke case has switched it on: the ordinary smoke
    // previews run with the screen's own room, so the room cannot make them disappear.
    match SMOKE_ROOM_H
        .load(Ordering::Acquire)
        .then(|| crate::dev_flags::value("smoke-dock-room-h"))
        .flatten()
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|room| room.is_finite() && *room > 0.0)
    {
        Some(room) => {
            let bottom = screen.max_y();
            Rect::new(
                visible.x,
                (bottom - room).max(visible.y),
                visible.w,
                (bottom - (bottom - room).max(visible.y)).max(1.0),
            )
        }
        None => visible,
    }
}

fn take_pending_open(request: u64) -> Option<PendingOpen> {
    let mut pending = PENDING_OPEN.lock().unwrap();
    if pending.as_ref().is_some_and(|open| open.request == request) {
        pending.take()
    } else {
        None
    }
}

fn tick() {
    if other_panel_visible() {
        hide_panel();
        // A restore that was decided before the other panel came up still has to run for the rest of
        // its window: this early return used to be the one path that dropped it.
        drain_peek_restores();
        return;
    }
    let now = Instant::now();
    let pointer = pointer_in_cg().unwrap_or((f64::NAN, f64::NAN));
    // Releasing the press and its latch happens here, before any decision this tick makes: leaving
    // the dismissed tile is what makes the next hover able to open a preview again.
    release_dismiss_state(pointer);
    if panel::is_visible() {
        // A pointer still on the Dock's list is plausibly on its way to the cards -- the trip is
        // often diagonal and the whole upward move happens inside the Dock, because the panel's
        // bottom edge sits on the icon's top edge -- so it keeps the wide grace. Off the Dock
        // entirely it has really left: one sampling period of protection, then the close starts.
        let dock = *DOCK_STATE.lock().unwrap();
        let on_dock = dock_hit_contains(dock, pointer);
        panel::tick(now, pointer);
        panel::flush_records();
        let zone = panel::current_pointer_zone();
        // A hover switch is in flight while the pointer rests on the tile it targets: the
        // replacement opens inside this same window in a few hundred milliseconds, so for the
        // close timer that tile counts as the panel's own ground. Without this the switch raced
        // the grace -- 200ms of open delay plus the collection sits exactly on the 250ms the
        // grace allows -- and the panel faded an instant before its replacement arrived.
        // The two locks are taken in sequence, never nested: the rest of this module only ever
        // holds one of them at a time, and keeping it that way leaves no ordering to audit.
        let pending_hit = PENDING_OPEN.lock().unwrap().as_ref().map(|open| open.hit);
        let switch_hit = pending_hit.or_else(|| {
            let current_request = REQUEST.load(Ordering::Acquire);
            COLLECT_CONTEXT
                .lock()
                .unwrap()
                .as_ref()
                .filter(|context| decisions::event_is_current(context.request, current_request))
                .map(|context| context.hit)
        });
        let current_hit = CURRENT_APP.lock().unwrap().as_ref().map(|app| app.hit);
        let settling = [switch_hit, current_hit]
            .into_iter()
            .flatten()
            .any(|hit| hit.contains_current(pointer, dock));
        let close_zone = if settling && matches!(zone, PointerZone::Outside) {
            PointerZone::Anchor
        } else {
            zone
        };
        let phase = *CLOSE_PHASE.lock().unwrap();
        if DEV_PANEL_PINNED.load(Ordering::Acquire) {
            // A development-opened panel is pinned: the close decision reads the real pointer,
            // which a smoke driving synthetic positions never places inside the panel, so every
            // pump window would otherwise arm the fade and make the panel non-interactive under
            // the assertions (a fading panel ignores reclassification by design).
        } else {
            match decisions::close_decision(close_zone, on_dock, now, phase) {
                CloseDecision::Keep => {
                    // A fade already playing out is cancelled here: the panel is the user's again,
                    // so it comes back whole rather than vanishing under the pointer.
                    panel::cancel_fade();
                    *CLOSE_PHASE.lock().unwrap() = None;
                }
                CloseDecision::Wait => {}
                CloseDecision::Arm(at) => {
                    if on_dock {
                        log_debug!(
                            "[dock-preview] pointer left the anchor tile; the leave grace decides"
                        );
                    }
                    *CLOSE_PHASE.lock().unwrap() = Some(decisions::ClosePhase::Armed(at));
                }
                CloseDecision::Fade => {
                    // Reduce Motion keeps the old instant close: a dissolve is exactly the motion it
                    // asks to be spared.
                    if crate::theme::reduce_motion_enabled() {
                        hide_panel_preserving_open();
                    } else {
                        panel::begin_fade();
                        *CLOSE_PHASE.lock().unwrap() = Some(decisions::ClosePhase::Fading(now));
                    }
                }
                CloseDecision::HideNow => hide_panel_preserving_open(),
            }
        }
        // Only while the panel is up: the peek acts on its cards, and a hidden panel has none.
        if panel::is_visible() {
            step_peek(now, zone);
            release_peek_hold_if_left(zone);
        }
    } else {
        // No panel, no card: anything the peek was holding goes back.
        release_peek();
    }
    // A pending restore is retried on the tick's own cadence, WHETHER OR NOT the panel is up: a peek
    // whose front was unreadable when the pointer left often ends exactly because the panel is
    // closing, and gating this on `panel::is_visible()` left that request queued until it expired.
    drain_peek_restores();
    let pending_snapshot = {
        let pending = PENDING_OPEN.lock().unwrap();
        pending
            .as_ref()
            .map(|open| (open.at, open.pid, open.hit, open.request))
    };
    if let Some((at, pid, hit, request)) = pending_snapshot {
        let state = *DOCK_STATE.lock().unwrap();
        let Some(screen) = state.screen else {
            if take_pending_open(request).is_some() {
                log_debug!("[dock-preview] open cancelled: the Dock screen is unknown");
            }
            return;
        };
        let pointer = pointer_in_cg();
        let pointer_on_tile = pointer.is_some_and(|point| hit.contains_current(point, state));
        let enabled_now = is_enabled();
        let other_panel = other_panel_visible();
        let (next_at, action) = decisions::pending_open_action(
            now,
            at,
            enabled_now,
            state.revealed,
            pointer_on_tile,
            other_panel,
        );
        let mut start_open = None;
        let mut cancel_open = false;
        let mut deferred = false;
        {
            let mut pending = PENDING_OPEN.lock().unwrap();
            if pending
                .as_ref()
                .is_some_and(|current| current.request == request)
            {
                match action {
                    decisions::PendingOpenAction::Wait => {
                        if let Some(current) = pending.as_mut() {
                            current.at = next_at;
                            if !pointer_on_tile && !current.deferred {
                                current.deferred = true;
                                deferred = true;
                            }
                        }
                    }
                    decisions::PendingOpenAction::Cancel => {
                        pending.take();
                        cancel_open = true;
                    }
                    decisions::PendingOpenAction::Open => {
                        start_open = pending.take();
                    }
                }
            }
        }
        if deferred {
            log_debug!(
                "[dock-preview] open deferred: the pointer left the tile lane for pid={pid}"
            );
        }
        if cancel_open {
            // The predicate values, not just a verdict: "the pointer is no longer on the tile" was the
            // only line, so a hover that opened nothing could not be told from a Dock that never
            // reported it.
            log_debug!(
                "[dock-preview] open cancelled (enabled {enabled_now}, revealed {}, pointer {pointer:?} on tile {:?} ({pointer_on_tile}), other panel {other_panel})",
                state.revealed,
                hit.tile
            );
            // Pointer-only misses return Wait before this branch, so a cancel here is one of the
            // hard blockers and ends even a panel that is already on screen.
            hide_panel();
            return;
        }
        if let Some(open) = start_open {
            // A press that dismissed this tile holds it closed until the pointer leaves it. The pending
            // entry is already consumed, so this only drops the open; the latch stays for the next
            // notification.
            if decisions::dismissed_tile_suppresses(current_dismissed_tile(), open.pid, pointer) {
                log_debug!("[dock-preview] open suppressed: the tile was pressed");
                return;
            }
            let visible = visible_frame_of(screen);
            *COLLECT_CONTEXT.lock().unwrap() = Some(CollectContext {
                request: open.request,
                bundle: open.bundle.clone(),
                hit: open.hit,
                visible,
                dev: false,
                pid: open.pid,
            });
            spawn_collector(open.request, open.pid, open.bundle);
        }
    }
}

fn spawn_collector(request: u64, pid: i32, bundle: String) {
    log_debug!("[dock-preview] collecting windows for pid={pid} bundle={bundle}");
    let _ = std::thread::Builder::new()
        .name("com.eacryo.oh-my-tab.dock-preview-collect".to_string())
        .spawn(move || {
            let collected = windows::collect(pid);
            RESULTS.lock().unwrap().push((request, collected));
            post_event_to_main();
        });
}

fn take_collect_context(request: u64) -> Option<CollectContext> {
    let mut slot = COLLECT_CONTEXT.lock().unwrap();
    match slot.as_ref() {
        Some(context) if context.request == request => slot.take(),
        _ => None,
    }
}

fn drain_results() {
    let results: Vec<CollectorResult> = {
        let mut queue = RESULTS.lock().unwrap();
        std::mem::take(&mut *queue)
    };
    for (request, collected) in results {
        if !decisions::event_is_current(request, REQUEST.load(Ordering::Acquire)) {
            continue;
        }
        // A result ENDS its collection whether it carries windows, carries none (an excluded or
        // windowless app), or failed. Leaving the context behind made the close logic treat the
        // finished pass as an in-flight hover switch forever.
        let context = take_collect_context(request);
        let Some(collected) = collected else {
            log_debug!("[dock-preview] collection returned nothing");
            continue;
        };
        if collected.windows.is_empty() {
            log_debug!("[dock-preview] app has no previewable windows");
            continue;
        }
        let Some(context) = context else {
            continue;
        };
        if context.pid != collected.pid {
            continue;
        }
        if !context.dev {
            // A slow Accessibility pass can finish after the pointer left the tile or after another
            // floating surface took the screen; a request id alone is not evidence of hover.
            let selection = *DOCK_SELECTION.lock().unwrap();
            let dock = *DOCK_STATE.lock().unwrap();
            let same_selection = matches!(selection, Some((pid, _)) if pid == collected.pid);
            let pointer_near_tile =
                pointer_in_cg().is_some_and(|point| context.hit.contains_current(point, dock));
            let still_hovered =
                matches!(selection, Some((pid, true)) if pid == collected.pid) && pointer_near_tile;
            let other_panel = other_panel_visible();
            if !still_hovered || other_panel {
                if decisions::stale_collection_action(same_selection, other_panel)
                    == decisions::StaleCollectionAction::RetryOpen
                {
                    // The collection itself was valid; only its final pointer sample missed. Recreate
                    // the open instead of depending on the observer to emit the same tile again.
                    *PENDING_OPEN.lock().unwrap() = Some(PendingOpen {
                        at: Instant::now() + decisions::OPEN_DELAY,
                        pid: context.pid,
                        bundle: context.bundle.clone(),
                        hit: context.hit,
                        request,
                        deferred: true,
                    });
                    log_debug!(
                        "[dock-preview] collection finished during a pointer miss; the open is re-armed for pid={}",
                        collected.pid
                    );
                } else {
                    log_debug!(
                        "[dock-preview] collected windows are stale for pid={}",
                        collected.pid
                    );
                }
                continue;
            }
        }
        let (anchor, edge, visible) = (context.hit.tile, context.hit.edge, context.visible);
        let bundle = context.bundle.clone();
        PENDING_OPEN.lock().unwrap().take();
        let ticket = crate::thumbnail::begin_dock_capture_epoch();
        // The panel the replacement lands in may be one that stayed on screen through the hover
        // switch: every card a peek could still refer to is about to be rebuilt away, so the
        // front and the hold are released here for the same reason `hide_panel` releases them.
        restore_peek();
        peek_session_reset();
        let app = CurrentApp {
            pid: collected.pid,
            identity_key: collected.identity_key.clone(),
            process_start_time_us: collected.process_start_time_us,
            hit: context.hit,
            request,
        };
        let panel_request = panel::PanelRequest {
            pid: collected.pid,
            thumbnail_generation: collected.thumbnail_generation,
            bundle: bundle.clone(),
            identity_key: collected.identity_key.clone(),
            process_start_time_us: collected.process_start_time_us,
            windows: collected.windows,
            anchor,
            edge,
            visible,
        };
        if panel::show(panel_request, request, ticket) {
            *CURRENT_APP.lock().unwrap() = Some(app);
            *CLOSE_PHASE.lock().unwrap() = None;
            if !context.dev {
                start_dock_reveal_keeper(anchor, edge);
            }
            PREVIEW_OPENS.fetch_add(1, Ordering::AcqRel);
            log_info!("[dock-preview] panel shown for pid={}", collected.pid);
            crate::e2e_state::record("dock_preview_show");
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Tick timer
// ---------------------------------------------------------------------------------------------

fn start_tick_timer() {
    crate::assert_main_thread("dock_preview::start_tick_timer");
    let target = controller_target();
    let interval = TICK_INTERVAL.as_secs_f64();
    unsafe {
        let timer: *mut AnyObject = msg_send![
            class!(NSTimer),
            scheduledTimerWithTimeInterval: interval,
            target: target,
            selector: sel!(dockPreviewTick:),
            userInfo: std::ptr::null::<AnyObject>(),
            repeats: true
        ];
        if !timer.is_null() {
            *TICK_TIMER.lock().unwrap() = Some(timer);
        }
    }
}

fn stop_tick_timer() {
    if let Ok(mut slot) = TICK_TIMER.lock() {
        if let Some(timer) = slot.take() {
            unsafe {
                let _: () = msg_send![timer, invalidate];
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Objective-C target
// ---------------------------------------------------------------------------------------------

fn controller_target() -> *mut AnyObject {
    static CLASS: std::sync::OnceLock<crate::ffi::StaticClass> = std::sync::OnceLock::new();
    static INSTANCE: std::sync::OnceLock<crate::ffi::CallbackTarget> = std::sync::OnceLock::new();
    INSTANCE
        .get_or_init(|| {
            let class = crate::ffi::StaticClass::register_once(
                &CLASS,
                c"OhMyTabDockPreviewController",
                || {
                    crate::ffi::build_class(
                        c"OhMyTabDockPreviewController",
                        class!(NSObject),
                        |builder| unsafe {
                            builder.add_method::<AnyObject, _>(
                                sel!(dockPreviewEvent:),
                                on_event
                                    as unsafe extern "C" fn(
                                        *mut AnyObject,
                                        objc2::runtime::Sel,
                                        *mut AnyObject,
                                    ),
                            );
                            builder.add_method::<AnyObject, _>(
                                sel!(dockPreviewPeekRestoreSettle:),
                                on_peek_restore_settle
                                    as unsafe extern "C" fn(
                                        *mut AnyObject,
                                        objc2::runtime::Sel,
                                        *mut AnyObject,
                                    ),
                            );
                            builder.add_method::<AnyObject, _>(
                                sel!(dockPreviewTick:),
                                on_tick
                                    as unsafe extern "C" fn(
                                        *mut AnyObject,
                                        objc2::runtime::Sel,
                                        *mut AnyObject,
                                    ),
                            );
                        },
                    )
                },
            );
            let instance: *mut AnyObject = unsafe { msg_send![class.0 as *mut AnyObject, new] };
            crate::ffi::CallbackTarget::new(instance)
        })
        .0
}

// ---------------------------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------------------------

fn running_pid(pid: i32) -> Option<i32> {
    unsafe {
        let app: *mut AnyObject = msg_send![
            class!(NSRunningApplication),
            runningApplicationWithProcessIdentifier: pid
        ];
        if app.is_null() {
            None
        } else {
            Some(pid)
        }
    }
}

fn bundle_for_pid(pid: i32) -> Option<String> {
    unsafe { crate::app_identity::bundle_id_for_pid(pid) }
}

fn running_pid_for_bundle(bundle: &str) -> Option<i32> {
    unsafe {
        let ns_bundle = make_nsstring(bundle);
        let apps: *mut AnyObject = msg_send![
            class!(NSRunningApplication),
            runningApplicationsWithBundleIdentifier: ns_bundle
        ];
        crate::ffi::release_obj(ns_bundle);
        if apps.is_null() {
            return None;
        }
        let count: usize = msg_send![apps, count];
        if count == 0 {
            return None;
        }
        let app: *mut AnyObject = msg_send![apps, objectAtIndex: 0usize];
        if app.is_null() {
            None
        } else {
            Some(msg_send![app, processIdentifier])
        }
    }
}

fn json_string(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Whether the Dock preview's own panel is visible, for the smoke runner.
pub(crate) fn panel_is_visible() -> bool {
    panel::is_visible()
}

/// The card count in the visible panel (smoke assertions).
pub(crate) fn visible_card_count() -> usize {
    panel::visible_card_count()
}

/// The panel's screen rectangle in top-left coordinates (smoke assertions).
pub(crate) fn panel_rect() -> Option<Rect> {
    panel::panel_frame()
}

/// Presses that dismissed a preview, for the smoke assertion.
pub(crate) fn press_dismissals() -> u64 {
    PRESS_DISMISSALS.load(Ordering::Relaxed)
}

/// Whether the panel's cards are all with a frame or an icon placeholder (never a blank card).
pub(crate) fn cards_are_renderable() -> bool {
    panel::cards_are_renderable()
}

// ---------------------------------------------------------------------------------------------
// M2 smoke runner (child process; reports its own verdict)
// ---------------------------------------------------------------------------------------------

/// Drive the real panel for a controlled window of this process and assert the facts the panel
/// owns. Runs inside the smoke child (a real NSApplication on the main thread). Returns the number
/// of checks that held.
pub(crate) enum SmokeFailure {
    /// The machine cannot run the check (for example no Screen Recording); not a product defect.
    NotRun(String),
    /// A product assertion failed.
    Failed(String),
}

/// The switch value the smoke found, restored on cleanup so the run cannot leave the in-memory
/// configuration flipped for whatever follows it.
static SMOKE_ORIGINAL_DOCK_ENABLED: Mutex<Option<bool>> = Mutex::new(None);
/// The threshold the smoke found, restored on cleanup on the same rule.
static SMOKE_ORIGINAL_THRESHOLD: Mutex<Option<u32>> = Mutex::new(None);
/// The list-mode switch the smoke found, restored on cleanup on the same rule.
static SMOKE_ORIGINAL_LIST_MODE: Mutex<Option<bool>> = Mutex::new(None);

/// Drive the real panel for this process and assert the facts it owns. Runs inside the smoke child
/// (a real NSApplication on the main thread). Returns the number of checks that held.
pub(crate) fn smoke_runner() -> Result<u32, SmokeFailure> {
    crate::assert_main_thread("dock_preview::smoke_runner");
    // A headless session has no display to place the panel on; that is an environment limit, not
    // a product failure. Ask the display server rather than this module's synthetic bounds helper.
    if active_display_count() == 0 {
        return Err(SmokeFailure::NotRun(
            "no active display to place the preview panel on".into(),
        ));
    }
    let long_title = "Dock preview smoke title that is deliberately far wider than one card header";
    // Establish a real false -> true (and later true -> false) transition for this process: the
    // `Settings` source only acts on a changed value, so the in-memory configuration has to be the
    // one the runtime entry reads. The original value is restored on cleanup.
    //
    // The threshold is pinned for the run as well: a two-window row case is a row only while the
    // threshold is at least 2, and a user whose configuration says 1 must not turn it into a list.
    // The list-mode switch is pinned off for the same reason: the card cases below assert the
    // row presentation, and a user who keeps the list presentation on must not turn them into a
    // false failure -- the product is then correctly showing the list they asked for.
    let (original, original_threshold, original_list_mode) = crate::config::CONFIG
        .read()
        .map(|config| {
            (
                config.dock_preview.enabled,
                config.dock_preview.cards_per_row,
                config.dock_preview.list_mode,
            )
        })
        .unwrap_or((true, crate::config::DOCK_CARDS_PER_ROW_DEFAULT, false));
    *SMOKE_ORIGINAL_DOCK_ENABLED.lock().unwrap() = Some(original);
    *SMOKE_ORIGINAL_THRESHOLD.lock().unwrap() = Some(original_threshold);
    *SMOKE_ORIGINAL_LIST_MODE.lock().unwrap() = Some(original_list_mode);
    if let Ok(mut config) = crate::config::CONFIG.write() {
        config.dock_preview.enabled = false;
        config.dock_preview.cards_per_row = crate::config::DOCK_CARDS_PER_ROW_DEFAULT;
        config.dock_preview.list_mode = false;
    }
    // The switch is exercised through the runtime entry the settings row reaches, not by calling
    // the module directly: the same flags, the same startup/stop path, the same UI refresh.
    set_switch_through_runtime(true, crate::runtime_config::ConfigChangeSource::Startup)?;
    if let Ok(mut config) = crate::config::CONFIG.write() {
        config.dock_preview.enabled = true;
    }
    if !is_enabled() {
        return Err(SmokeFailure::Failed(
            "the Dock preview observer did not start".into(),
        ));
    }
    // The list-mode degradation runs first and in every environment: it needs no capture
    // permission, and the card cases below depend on the presentation it verifies being correct.
    let mut checks = smoke_list_mode_switch()?;
    // Every card case after this point asserts the row presentation, which a missing Screen
    // Recording permission makes unreachable by design (the panel degrades to the list). On such
    // a host the product is correct and the cases cannot decide, so the run is NOT RUN rather
    // than a false failure.
    if !crate::thumbnail::capture_allowed() {
        return Err(SmokeFailure::NotRun(
            "no Screen Recording permission: the card cases assert a presentation the panel              correctly never shows without it"
                .into(),
        ));
    }
    let window = unsafe { control_window("Dock preview smoke target") };
    if window.is_null() {
        return Err(SmokeFailure::Failed(
            "could not create the controlled window".into(),
        ));
    }
    if !dev_show_synthetic(&[long_title, "Second window"]) {
        return Err(SmokeFailure::Failed(
            "the panel did not appear for the synthetic window list".into(),
        ));
    }
    pump(Duration::from_millis(120));
    if !panel_is_visible() {
        return Err(SmokeFailure::Failed(
            "the panel reported invisible right after it appeared".into(),
        ));
    }
    checks += 1;
    if visible_card_count() != 2 {
        return Err(SmokeFailure::Failed(
            "the panel did not show one card per window".into(),
        ));
    }
    checks += 1;
    let Some(rect) = panel_rect() else {
        return Err(SmokeFailure::Failed(
            "the panel has no screen rectangle".into(),
        ));
    };
    let screen = primary_screen_bounds_cg();
    if rect.w <= 0.0
        || rect.h <= 0.0
        || rect.x < screen.x - 1.0
        || rect.y < screen.y - 1.0
        || rect.max_x() > screen.max_x() + 1.0
        || rect.max_y() > screen.max_y() + 1.0
    {
        return Err(SmokeFailure::Failed(format!(
            "the panel is outside the screen: {rect:?} in {screen:?}"
        )));
    }
    checks += 1;
    if !cards_are_renderable() {
        return Err(SmokeFailure::Failed(
            "a card is neither a frame nor a placeholder".into(),
        ));
    }
    checks += 1;
    // The title tooltip: a truncated title, the pointer resting on its own box, then the pointer
    // leaving it. This is the real tooltip panel and the real decision path, driven by a position
    // the way the tick reads one. Three cards, because with three the panel's centre is the SECOND
    // card's centre: a panel-centred tooltip lands on the neighbour, which is the defect the
    // position assertion below pins.
    let tooltip_titles = [long_title, "Second window", "Third window"];
    if !dev_show_synthetic(&tooltip_titles) {
        return Err(SmokeFailure::Failed(
            "the panel did not show three cards for the tooltip checks".into(),
        ));
    }
    pump(Duration::from_millis(80));
    if visible_card_count() != 3 {
        return Err(SmokeFailure::Failed(format!(
            "the tooltip case got {} cards instead of three",
            visible_card_count()
        )));
    }
    if !panel::title_is_truncated(0) {
        return Err(SmokeFailure::Failed(
            "the long title was not detected as truncated; the tooltip check cannot decide".into(),
        ));
    }
    if panel::title_is_truncated(1) {
        return Err(SmokeFailure::Failed(
            "the short neighbour was detected as truncated; the negative check cannot decide"
                .into(),
        ));
    }
    let Some(title_rect) = panel::title_rect_for_smoke(0) else {
        return Err(SmokeFailure::Failed(
            "the title box has no screen rectangle".into(),
        ));
    };
    let title_center = (
        title_rect.x + title_rect.w / 2.0,
        title_rect.y + title_rect.h / 2.0,
    );
    let Some(short_rect) = panel::title_rect_for_smoke(1) else {
        return Err(SmokeFailure::Failed(
            "the neighbour's title box has no screen rectangle".into(),
        ));
    };
    let short_center = (
        short_rect.x + short_rect.w / 2.0,
        short_rect.y + short_rect.h / 2.0,
    );
    let t0 = Instant::now();
    panel::tick(t0, title_center);
    panel::tick(
        t0 + crate::dock_preview::decisions::TOOLTIP_DELAY + Duration::from_millis(40),
        title_center,
    );
    panel::flush_records();
    let (tooltip_visible, tooltip_text) = panel::tooltip_state();
    if !tooltip_visible || tooltip_text != long_title {
        return Err(SmokeFailure::Failed(
            "the full-title tooltip did not appear over a truncated title".into(),
        ));
    }
    checks += 1;
    // The window sits over the CARD that owns the title, not over the panel. The panel rectangle is
    // re-read here: the two-card panel measured earlier is not this three-card one.
    let Some(panel_now) = panel_rect() else {
        return Err(SmokeFailure::Failed(
            "the tooltip case's panel has no rectangle".into(),
        ));
    };
    let Some(card_rect) = panel::list_facts().and_then(|facts| facts.item_screen.first().copied())
    else {
        return Err(SmokeFailure::Failed(
            "the tooltip case published no card rectangle".into(),
        ));
    };
    let Some(tooltip_rect) = panel::tooltip_frame_for_smoke() else {
        return Err(SmokeFailure::Failed(
            "the tooltip window has no screen rectangle".into(),
        ));
    };
    let visible = visible_frame_of(screen);
    if tooltip_rect.x < visible.x - 0.5
        || tooltip_rect.max_x() > visible.max_x() + 0.5
        || tooltip_rect.y < visible.y - 0.5
        || tooltip_rect.max_y() > visible.max_y() + 0.5
    {
        return Err(SmokeFailure::Failed(format!(
            "the tooltip is outside the visible frame: {tooltip_rect:?} in {visible:?}"
        )));
    }
    // The one horizontal position the window can have: centred on the hovered card, clamped into
    // the visible frame when the tooltip is wider than the room beside it.
    let centred_x = card_rect.x + card_rect.w / 2.0 - tooltip_rect.w / 2.0;
    let expected_x = centred_x.clamp(visible.x, (visible.max_x() - tooltip_rect.w).max(visible.x));
    if (tooltip_rect.x - expected_x).abs() > 1.0 {
        return Err(SmokeFailure::Failed(format!(
            "the tooltip is not centred over the hovered card: {tooltip_rect:?} vs {card_rect:?}"
        )));
    }
    // Above the panel, or below it when the space above does not fit; never across the cards.
    let above = tooltip_rect.max_y() <= panel_now.y + 0.5;
    let below = tooltip_rect.y >= panel_now.max_y() - 0.5;
    if !above && !below {
        return Err(SmokeFailure::Failed(format!(
            "the tooltip overlaps the panel: {tooltip_rect:?} vs {panel_now:?}"
        )));
    }
    checks += 1;
    // A geometry refresh for the SAME Dock item must keep the tooltip where it is (the observer may
    // publish the same item twice); hiding it here is the regression this pins. The rest clock is
    // aged first, because the refresh re-decides with the real clock while the ticks above used
    // constructed times.
    panel::dev_age_title_hover_for_smoke(
        crate::dock_preview::decisions::TOOLTIP_DELAY + Duration::from_millis(100),
    );
    if !panel::refresh_anchor_for_smoke() {
        return Err(SmokeFailure::Failed(
            "the geometry refresh for the same anchor was refused".into(),
        ));
    }
    panel::flush_records();
    let Some(refreshed) = panel::tooltip_frame_for_smoke() else {
        return Err(SmokeFailure::Failed(
            "the geometry refresh took the tooltip window down".into(),
        ));
    };
    if !panel::tooltip_window_visible()
        || (refreshed.x - tooltip_rect.x).abs() > 0.5
        || (refreshed.y - tooltip_rect.y).abs() > 0.5
    {
        return Err(SmokeFailure::Failed(format!(
            "a same-anchor refresh moved or hid the tooltip: {tooltip_rect:?} -> {refreshed:?}"
        )));
    }
    checks += 1;
    // Moving onto a COMPLETE title takes the tooltip down at once and keeps it down past the delay.
    // Both halves matter: "not yet" alone would pass an implementation that shows every title late.
    let t1 = Instant::now();
    panel::tick(t1, short_center);
    panel::flush_records();
    if panel::tooltip_window_visible() {
        return Err(SmokeFailure::Failed(
            "the tooltip stayed up over a complete title".into(),
        ));
    }
    panel::tick(
        t1 + crate::dock_preview::decisions::TOOLTIP_DELAY + Duration::from_millis(40),
        short_center,
    );
    panel::flush_records();
    if panel::tooltip_window_visible() {
        return Err(SmokeFailure::Failed(
            "a complete title showed a tooltip after the full delay".into(),
        ));
    }
    checks += 1;
    // Back onto the truncated title, then away: the tooltip returns and then goes.
    let t2 = Instant::now();
    panel::tick(t2, title_center);
    panel::tick(
        t2 + crate::dock_preview::decisions::TOOLTIP_DELAY + Duration::from_millis(40),
        title_center,
    );
    panel::flush_records();
    if !panel::tooltip_window_visible() {
        return Err(SmokeFailure::Failed(
            "the tooltip did not come back on the truncated title".into(),
        ));
    }
    panel::tick(
        t2 + Duration::from_secs(2),
        (screen.x + 5.0, screen.y + 5.0),
    );
    panel::flush_records();
    if panel::tooltip_state().0 {
        return Err(SmokeFailure::Failed(
            "the tooltip stayed visible after the pointer left the title".into(),
        ));
    }
    checks += 1;
    // A press on the Dock dismisses the preview on the press itself. The check drives the entry the
    // Dock tap calls, so the panel's teardown is asserted without a real Dock click; the pump stays
    // well inside the pointer-left close grace, so only the press can explain a hidden panel.
    if !dev_show_synthetic(&tooltip_titles) {
        return Err(SmokeFailure::Failed(
            "the panel did not reappear for the Dock-press check".into(),
        ));
    }
    pump(Duration::from_millis(60));
    if !panel_is_visible() {
        return Err(SmokeFailure::Failed(
            "the panel was already hidden before the Dock-press check".into(),
        ));
    }
    let dismissals = press_dismissals();
    let session = SESSION.load(Ordering::Acquire);
    if session == 0 {
        return Err(SmokeFailure::Failed(
            "the smoke has no observer session to report a press for".into(),
        ));
    }
    note_dock_click((screen.x + screen.w / 2.0, screen.max_y() - 30.0), session);
    pump(Duration::from_millis(60));
    if panel_is_visible() {
        return Err(SmokeFailure::Failed(
            "the panel stayed open after a press on the Dock".into(),
        ));
    }
    if press_dismissals() != dismissals + 1 {
        return Err(SmokeFailure::Failed(
            "the press did not take the dismissal path".into(),
        ));
    }
    checks += 1;
    // The list and the threshold run BEFORE the disable below: turning the feature off leaves it
    // off for the rest of the process, and every later case has to re-enable it to show anything.
    checks += smoke_list_mode()?;
    checks += smoke_threshold_change()?;
    // Turning the feature off through the same runtime entry must tear both panels down.
    if !dev_show_synthetic(&tooltip_titles) {
        return Err(SmokeFailure::Failed(
            "the panel did not reappear for the disable check".into(),
        ));
    }
    pump(Duration::from_millis(120));
    // Put the tooltip back on screen before the disable check: the earlier assertion took it down
    // by moving the pointer away, so a teardown that forgot the tooltip would go unnoticed.
    // The tooltip rest timer starts at the first tick that lands on the title and measures real
    // time from there, so the two ticks have to span the delay themselves. A fixed timestamp from
    // the start of the smoke is already in the past once the earlier cases took longer than a few
    // seconds, which made this check depend on how fast the machine ran the cases before it.
    let t3 = Instant::now() + Duration::from_millis(60);
    panel::tick(t3, title_center);
    panel::tick(
        t3 + crate::dock_preview::decisions::TOOLTIP_DELAY + Duration::from_millis(40),
        title_center,
    );
    panel::flush_records();
    if !panel::tooltip_window_visible() {
        return Err(SmokeFailure::Failed(
            "the tooltip could not be shown for the disable check".into(),
        ));
    }
    checks += 1;
    // Disable through the Settings source: the change flag must be what starts the teardown, not
    // the unconditional Startup seed path.
    set_switch_through_runtime(false, crate::runtime_config::ConfigChangeSource::Settings)?;
    pump(Duration::from_millis(200));
    if panel_is_visible() || panel::tooltip_window_visible() {
        return Err(SmokeFailure::Failed(
            "the panel or its tooltip stayed open after the feature was turned off".into(),
        ));
    }
    checks += 1;
    unsafe {
        let _: () = msg_send![window, orderOut: std::ptr::null::<AnyObject>()];
        crate::ffi::release_obj(window);
    }
    Ok(checks)
}

/// The list-mode degradation driven through the runtime entry: an open panel must drop when the
/// switch flips (it was laid out for the other presentation), the same windows must reopen as a
/// list while the switch is on, and flipping it back must restore the presentation the count and
/// the capture permission decide. The case is permission-independent: the expected mode after the
/// restore is computed from the same inputs the panel uses.
fn smoke_list_mode_switch() -> Result<u32, SmokeFailure> {
    let mut checks = 0;
    let titles = ["list-mode switch one", "list-mode switch two"];
    if !dev_show_synthetic(&titles) {
        return Err(SmokeFailure::Failed(
            "the panel did not open for the list-mode switch case".into(),
        ));
    }
    pump(Duration::from_millis(120));
    if !panel_is_visible() {
        return Err(SmokeFailure::Failed(
            "the panel was not visible before the list-mode flip".into(),
        ));
    }
    checks += 1;
    // The flip must drop the open panel through the runtime entry's layout-change path: it was
    // laid out for a presentation the configuration no longer wants. The hide is synchronous
    // inside the apply (`hide_for_layout_change` calls `hide_panel` directly), so the assertion
    // runs before the run loop advances: waiting any longer would let the pointer-away close
    // grace pass it even if the invalidation never fired.
    set_list_mode_through_runtime(true, crate::runtime_config::ConfigChangeSource::Settings)?;
    if panel_is_visible() {
        return Err(SmokeFailure::Failed(
            "the panel stayed open after the list-mode switch flipped on".into(),
        ));
    }
    checks += 1;
    // The same two windows -- a count the pinned threshold would show as cards -- must now open
    // as a list.
    if !dev_show_synthetic(&titles) {
        return Err(SmokeFailure::Failed(
            "the panel did not reopen after the list-mode flip".into(),
        ));
    }
    pump(Duration::from_millis(120));
    if !panel_is_visible() {
        return Err(SmokeFailure::Failed(
            "the panel was not visible after reopening in list mode".into(),
        ));
    }
    let facts = panel::list_facts()
        .ok_or_else(|| SmokeFailure::Failed("the reopened panel published no facts".into()))?;
    if facts.mode != layout::PanelMode::List {
        return Err(SmokeFailure::Failed(format!(
            "two windows with the list-mode switch on opened as {:?}, not a list",
            facts.mode
        )));
    }
    checks += 2;
    // Flipping back drops the list panel too, and the reopen follows the count and the capture
    // permission again: cards only while the permission allows them.
    set_list_mode_through_runtime(false, crate::runtime_config::ConfigChangeSource::Settings)?;
    if panel_is_visible() {
        return Err(SmokeFailure::Failed(
            "the panel stayed open after the list-mode switch flipped back off".into(),
        ));
    }
    checks += 1;
    if !dev_show_synthetic(&titles) {
        return Err(SmokeFailure::Failed(
            "the panel did not reopen after the switch flipped back".into(),
        ));
    }
    pump(Duration::from_millis(120));
    if !panel_is_visible() {
        return Err(SmokeFailure::Failed(
            "the panel was not visible after reopening with the switch restored".into(),
        ));
    }
    let facts = panel::list_facts()
        .ok_or_else(|| SmokeFailure::Failed("the restored panel published no facts".into()))?;
    let expected = if crate::thumbnail::capture_allowed() {
        layout::PanelMode::Row
    } else {
        layout::PanelMode::List
    };
    if facts.mode != expected {
        return Err(SmokeFailure::Failed(format!(
            "two windows after the restore opened as {:?}, expected {expected:?}",
            facts.mode
        )));
    }
    checks += 2;
    hide_panel();
    pump(Duration::from_millis(60));
    Ok(checks)
}

/// The eight titles the list case opens with (distinct, so a row can be told from its neighbour).
const LIST_ROW_TITLES: [&str; 8] = [
    "list row one",
    "list row two",
    "list row three",
    "list row four",
    "list row five",
    "list row six",
    "list row seven",
    "list row eight",
];

/// Construct a scrolling case and assert the evidence for it.
///
/// The overflow is CONSTRUCTED, not hoped for: the controlled room is switched on here (and only
/// here, so the ordinary smoke previews keep the screen's own room), `max_scroll > 0` is asserted
/// before any behaviour is read from it, and the case is a six-window row at the minimum threshold
/// as well as a list.
fn smoke_list_mode() -> Result<u32, SmokeFailure> {
    if crate::dev_flags::value("smoke-dock-room-h").is_none()
        || crate::dev_flags::value("smoke-dock-room-w").is_none()
        || crate::dev_flags::value("smoke-dock-row-room-h").is_none()
    {
        return Err(SmokeFailure::NotRun(
            "--smoke-dock-room-h/-w and --smoke-dock-row-room-h were not all given, so at least one \
             case has no controlled overflow"
                .into(),
        ));
    }
    let mut checks = 0;
    SMOKE_ROOM_H.store(true, Ordering::Release);
    // Each case states its own budget: a short, wide room for the list, a narrow one for the card
    // grid. Measuring both from the display made the list fit on an ordinary screen and the cards
    // fit on a wide one.
    set_case_room("smoke-dock-room-h", "smoke-dock-room-w");
    checks += smoke_list_scroll()?;
    set_case_room("smoke-dock-row-room-h", "smoke-dock-room-w");
    checks += smoke_wrapped_rows()?;
    checks += smoke_tooltip_cases()?;
    checks += smoke_close_results_follow_panel_generation()?;
    checks += smoke_click_commit_follows_panel_generation()?;
    checks += smoke_close_empty_preserves_next_hover()?;
    SMOKE_ROOM_H.store(false, Ordering::Release);
    hide_panel();
    Ok(checks)
}

/// The room the NEXT development case is opened with.
///
/// `dev_show_windows` reads these two statics, so one runner can drive cases with different budgets
/// without re-launching: its argv is the process's only configuration channel and cannot change
/// mid-run.
fn set_case_room(height_flag: &str, width_flag: &str) {
    let parse = |flag: &str| {
        crate::dev_flags::value(flag)
            .and_then(|value| value.trim().parse::<f64>().ok())
            .filter(|room| room.is_finite() && *room > 0.0)
    };
    *CASE_ROOM_H.lock().unwrap() = parse(height_flag);
    *CASE_ROOM_W.lock().unwrap() = parse(width_flag);
}

/// The list layout: eight windows, a two-row viewport, and the three facts that make the layout
/// work -- a real overflow, AppKit's own clipping, and a scroll that moves only the content view.
fn smoke_list_scroll() -> Result<u32, SmokeFailure> {
    let titles: Vec<&str> = (1..=8).map(|index| LIST_ROW_TITLES[index - 1]).collect();
    if !dev_show_windows(&titles, DockEdge::Bottom) {
        return Err(SmokeFailure::Failed(
            "the panel did not open for the list check".into(),
        ));
    }
    pump(Duration::from_millis(120));
    let mut checks = 0;
    let facts = panel::list_facts()
        .ok_or_else(|| SmokeFailure::Failed("the open panel published no layout facts".into()))?;
    if facts.mode != layout::PanelMode::List {
        return Err(SmokeFailure::Failed(format!(
            "eight windows with a threshold of {} opened as {:?}, not a list",
            crate::dock_preview::cards_per_row(),
            facts.mode
        )));
    }
    checks += 1;
    // The proof that the case is a real overflow, before any behaviour is read from it, and that
    // the budget produced the viewport it promised: exactly two rows (a third would be the padding
    // allowance leaking back in, and would still "pass" a bare max_scroll check).
    if facts.max_scroll <= 0.0 || facts.full_rows != 2 {
        return Err(SmokeFailure::Failed(format!(
            "the controlled room produced max_scroll={} and full_rows={}, expected 2 complete rows \
             over a scrollable list",
            facts.max_scroll, facts.full_rows
        )));
    }
    // `full_rows` rounds down, so it hides a viewport a few points taller than two rows (which
    // would show a sliver of the third). Assert the height itself.
    let expected_viewport = 2.0 * crate::dock_preview::layout::ROW_H;
    let viewport_h = facts.viewport.h;
    if (viewport_h - expected_viewport).abs() > 0.5 {
        return Err(SmokeFailure::Failed(format!(
            "the controlled room produced a {viewport_h}pt viewport, expected exactly {expected_viewport}pt"
        )));
    }
    checks += 1;
    let (row_frame, viewport_frame, clipped) =
        panel::clip_evidence(0).map_err(SmokeFailure::Failed)?;
    let close_enough = |a: Rect, b: Rect| {
        (a.x - b.x).abs() <= 0.5
            && (a.y - b.y).abs() <= 0.5
            && (a.w - b.w).abs() <= 0.5
            && (a.h - b.h).abs() <= 0.5
    };
    // `clip_evidence` measures the row's PLATE, not the bare item: since the hover wash was
    // stretched into a full-width strip (747578d), the first/last row's plate reaches into the
    // panel padding (`list_plate_rect`), so it is PANEL_PAD taller than the item it covers.
    // Comparing the plate against the bare item rect failed a correct panel.
    let expected_plate = crate::dock_preview::layout::list_plate_rect(
        facts.item_screen[0],
        0,
        facts.item_screen.len(),
    );
    if !close_enough(row_frame, expected_plate) || !close_enough(viewport_frame, facts.viewport) {
        return Err(SmokeFailure::Failed(format!(
            "AppKit reports row {row_frame:?} / viewport {viewport_frame:?}, the panel published {:?} / {:?}",
            expected_plate, facts.viewport
        )));
    }
    if !clipped {
        return Err(SmokeFailure::Failed(
            "the row's clipping ancestor is not masksToBounds".into(),
        ));
    }
    checks += 1;
    let before = facts.scroll;
    panel::scroll_by(layout::Axis::Y, layout::ROW_H);
    panel::flush_records();
    let after = panel::list_facts()
        .ok_or_else(|| SmokeFailure::Failed("the panel facts vanished after a scroll".into()))?;
    if after.scroll <= before {
        return Err(SmokeFailure::Failed(format!(
            "a downward step did not scroll the list ({before} -> {})",
            after.scroll
        )));
    }
    checks += 1;
    panel::scroll_by(layout::Axis::Y, 10_000.0);
    panel::flush_records();
    let end = panel::list_facts()
        .ok_or_else(|| SmokeFailure::Failed("the panel facts vanished at the end".into()))?;
    if (end.scroll - end.max_scroll).abs() > 0.5 {
        return Err(SmokeFailure::Failed(format!(
            "the scroll is not clamped to the maximum ({} vs {})",
            end.scroll, end.max_scroll
        )));
    }
    let last = *end
        .item_screen
        .last()
        .ok_or_else(|| SmokeFailure::Failed("the list has no rows".into()))?;
    if !last.overlaps(end.viewport) {
        return Err(SmokeFailure::Failed(format!(
            "the last row {last:?} is outside the viewport {:?} at the end",
            end.viewport
        )));
    }
    checks += 1;
    hide_panel();
    Ok(checks)
}

/// The wrapped case: cards that do not fit one row wrap onto more rows, and a stack taller than the
/// room under the Dock scrolls downwards.
///
/// This replaced the old "one row scrolls sideways" case. With wrapping, a narrow room makes the row
/// wrap first; the sideways scroll is only reachable when a single card cannot fit the width at all.
fn smoke_wrapped_rows() -> Result<u32, SmokeFailure> {
    let original = crate::config::CONFIG.read().unwrap().clone();
    let mut roomy = original.clone();
    roomy.dock_preview.cards_per_row = crate::config::DOCK_CARDS_PER_ROW_MAX;
    let _ = crate::runtime_config::smoke_apply_threshold(&original, &roomy);
    let titles = [
        "wide one",
        "wide two",
        "wide three",
        "wide four",
        "wide five",
        "wide six",
    ];
    let restore = |original: &crate::config::Config| {
        let current = crate::config::CONFIG.read().unwrap().clone();
        let _ = crate::runtime_config::smoke_apply_threshold(&current, original);
    };
    if !dev_show_windows(&titles, DockEdge::Bottom) {
        restore(&original);
        return Err(SmokeFailure::Failed(format!(
            "the panel did not open for the wrapped check (room {}pt)",
            crate::dev_flags::value("smoke-dock-row-room-h").unwrap_or_default()
        )));
    }
    pump(Duration::from_millis(80));
    let facts = panel::list_facts()
        .ok_or_else(|| SmokeFailure::Failed("the card panel published no facts".into()))?;
    let screen = primary_screen_bounds_cg();
    let mut checks = 0;
    if facts.mode != layout::PanelMode::Row {
        return Err(SmokeFailure::Failed(
            "six windows at the maximum threshold should be cards, not a list".into(),
        ));
    }
    // The whole point of the case: the room is narrower than six cards, so they MUST have wrapped.
    if facts.card_rows < 2 {
        return Err(SmokeFailure::Failed(format!(
            "six cards in the controlled room opened as {} row(s), so the case proves nothing",
            facts.card_rows
        )));
    }
    if facts.columns == 0 || facts.columns >= titles.len() {
        return Err(SmokeFailure::Failed(format!(
            "the wrapped grid reports {} columns for {} cards",
            facts.columns,
            titles.len()
        )));
    }
    // The panel never grows past the screen, however many rows the cards need.
    if facts.viewport.x < screen.x - 1.0 || facts.viewport.max_x() > screen.max_x() + 1.0 {
        return Err(SmokeFailure::Failed(format!(
            "the grid's viewport {:?} leaves the screen {screen:?}",
            facts.viewport
        )));
    }
    checks += 1;
    // The controlled room is shorter than the wrapped stack, so the grid MUST scroll; a case that
    // does not overflow would only prove that nothing happened.
    if facts.max_scroll <= 0.0 {
        return Err(SmokeFailure::Failed(
            "the wrapped grid fits the controlled room without scrolling, so the case proves nothing"
                .into(),
        ));
    }
    {
        let before = facts.scroll;
        panel::scroll_by(layout::Axis::Y, layout::CARD_H);
        panel::flush_records();
        let after = panel::list_facts()
            .ok_or_else(|| SmokeFailure::Failed("the grid lost its facts".into()))?;
        if after.scroll <= before {
            return Err(SmokeFailure::Failed(
                "a vertical step did not scroll the wrapped grid".into(),
            ));
        }
        // Past the end: clamped, and the last row becomes reachable.
        panel::scroll_by(layout::Axis::Y, 10_000.0);
        panel::flush_records();
        let end = panel::list_facts()
            .ok_or_else(|| SmokeFailure::Failed("the grid lost its facts".into()))?;
        if (end.scroll - end.max_scroll).abs() > 0.5 {
            return Err(SmokeFailure::Failed(
                "the vertical scroll is not clamped".into(),
            ));
        }
        let last = *end
            .item_screen
            .last()
            .ok_or_else(|| SmokeFailure::Failed("the grid has no cards".into()))?;
        if !last.overlaps(end.viewport) {
            return Err(SmokeFailure::Failed(
                "the last card is unreachable at the end of the grid".into(),
            ));
        }
    }
    checks += 1;
    hide_panel();
    let current = crate::config::CONFIG.read().unwrap().clone();
    let _ = crate::runtime_config::smoke_apply_threshold(&current, &original);
    Ok(checks)
}

/// The request owning the smoke's current development panel.
fn close_smoke_request() -> Result<u64, SmokeFailure> {
    panel::current_request()
        .filter(|request| *request != 0)
        .ok_or_else(|| SmokeFailure::Failed("the close smoke has no current panel request".into()))
}

fn smoke_neighbour_selection(pid: i32, icon: Rect) -> Selection {
    Selection::App {
        pid: pid + 10_000,
        bundle: "dev.oh-my-tab.smoke-neighbour".to_string(),
        path: "/Applications/SmokeNeighbour.app".to_string(),
        title: "Smoke Neighbour".to_string(),
        icon,
        edge: DockEdge::Bottom,
    }
}

/// Hand one controlled Dock observation to the production event handler. The smoke deliberately
/// does not use the observer's queue: a real Dock notification must not interleave between the
/// controlled hover and its cancellation.
fn deliver_dock_selection_for_smoke(selection: Selection) -> Result<(), SmokeFailure> {
    let session = SESSION.load(Ordering::Acquire);
    if session == 0 {
        return Err(SmokeFailure::Failed(
            "the close-generation smoke has no observer session".into(),
        ));
    }
    let screen = primary_screen_bounds_cg();
    handle_event(DockEvent {
        session,
        sampled_at: Instant::now(),
        selection,
        list_frame: Some(Rect::new(screen.x, screen.max_y() - 64.0, screen.w, 64.0)),
        screen_frame: Some(screen),
        revealed: true,
    });
    Ok(())
}

/// Publish a controlled close outcome through the same queue and drain entry the worker uses. The
/// synthetic window never reaches a real AX worker, but every result-state transition after that
/// boundary is the production one.
fn deliver_close_outcome_for_smoke(request: u64, pid: i32, wid: u32, accepted: bool) {
    CLOSE_RESULTS.lock().unwrap().push(CloseOutcome {
        request,
        pid,
        wid,
        accepted,
    });
    drain_close_results();
}

/// Publish a controlled activation result through the same queue and drain entry the worker uses.
/// The validation itself is not what is under test here -- the commit decision after it is.
fn deliver_activation_result_for_smoke(request: u64, intent: u64, pid: i32, wid: u32, ok: bool) {
    ACTIVATE_RESULTS
        .lock()
        .unwrap()
        .push((request, intent, pid, wid, ok, false, false));
    drain_activate_results();
}

/// A parked restore the smoke controls end to end: the peek machinery is not what the click cases
/// assert, only what a click outcome does to the restore it suspended.
fn smoke_parked_restore(origin: i32) -> PeekRestore {
    PeekRestore {
        tried_in_this_callback: false,
        peeked: PeekTarget { pid: 10, wid: 11 },
        origin,
        focused_window: None,
        underlay: None,
        underlay_started_at: None,
        underlay_observed_at: None,
        underlay_settled_at: None,
        target_was_front: false,
        handoff_from: None,
        target_raise_generation: None,
        requested_at: Instant::now(),
    }
}

/// Activation results commit by the same rule as close results: the PANEL's generation, never the
/// global hover epoch. Brushing a neighbour tile allocates an epoch while the panel intentionally
/// stays on screen; a click that then commits must activate its window rather than requeue the
/// parked restore and drag the front back to the peek's origin -- the exact failure this case
/// reproduces. The counterfactual half proves a click whose panel really is gone still requeues.
fn smoke_click_commit_follows_panel_generation() -> Result<u32, SmokeFailure> {
    let mut checks = 0;
    let titles = ["click generation one", "click generation two"];
    if !dev_show_windows(&titles, DockEdge::Bottom) {
        return Err(SmokeFailure::Failed(
            "the panel did not open for the click-generation case".into(),
        ));
    }
    pump(Duration::from_millis(120));
    let pid = std::process::id() as i32;
    let request = close_smoke_request()?;

    // The neighbour brush: an epoch is allocated and then cancelled, exactly the sequence that
    // used to invalidate every click on the kept panel.
    let screen = primary_screen_bounds_cg();
    let epoch_before = REQUEST.load(Ordering::Acquire);
    deliver_dock_selection_for_smoke(smoke_neighbour_selection(
        pid,
        Rect::new(screen.x + 20.0, screen.max_y() - 56.0, 44.0, 56.0),
    ))?;
    if PENDING_OPEN.lock().unwrap().is_none() {
        return Err(SmokeFailure::Failed(
            "the neighbour hover did not allocate a pending open".into(),
        ));
    }
    deliver_dock_selection_for_smoke(Selection::None)?;
    if PENDING_OPEN.lock().unwrap().is_some() {
        return Err(SmokeFailure::Failed(
            "the cancelled neighbour hover kept its pending open".into(),
        ));
    }
    if REQUEST.load(Ordering::Acquire) <= epoch_before {
        return Err(SmokeFailure::Failed(
            "the neighbour brush did not advance the global epoch the case depends on".into(),
        ));
    }
    if panel::current_request() != Some(request) {
        return Err(SmokeFailure::Failed(
            "the neighbour brush replaced the panel it is supposed to keep".into(),
        ));
    }
    checks += 1;

    // The click commits even though the global epoch moved on: the restore is retired, not
    // requeued, and the panel closes the way a real choice closes it.
    let intent = next_click_intent();
    park_restores(intent, vec![smoke_parked_restore(pid)]);
    deliver_activation_result_for_smoke(request, intent, pid, 900_001, true);
    if CLICK_COMMITTED.load(Ordering::Acquire) != intent {
        return Err(SmokeFailure::Failed(
            "a click on the kept panel did not commit after a neighbour hover".into(),
        ));
    }
    if !PARKED_RESTORES.lock().unwrap().is_empty()
        || !PEEK_RESTORES_READY.lock().unwrap().is_empty()
    {
        return Err(SmokeFailure::Failed(
            "the committed click left its restore parked or requeued".into(),
        ));
    }
    if panel::is_visible() {
        return Err(SmokeFailure::Failed(
            "the committed click did not close the panel".into(),
        ));
    }
    checks += 1;

    // The counterfactual: a click whose panel really is gone still owes the peek its restore.
    if !dev_show_windows(&titles, DockEdge::Bottom) {
        return Err(SmokeFailure::Failed(
            "the panel did not reopen for the stale-click case".into(),
        ));
    }
    pump(Duration::from_millis(120));
    let stale_request = request;
    if panel::current_request() == Some(stale_request) {
        return Err(SmokeFailure::Failed(
            "the reopened panel kept the generation the stale case needs retired".into(),
        ));
    }
    let stale_intent = next_click_intent();
    park_restores(stale_intent, vec![smoke_parked_restore(pid)]);
    deliver_activation_result_for_smoke(stale_request, stale_intent, pid, 900_001, true);
    if CLICK_COMMITTED.load(Ordering::Acquire) == stale_intent {
        return Err(SmokeFailure::Failed(
            "a click on a retired panel generation committed".into(),
        ));
    }
    if PEEK_RESTORES_READY.lock().unwrap().len() != 1 {
        return Err(SmokeFailure::Failed(format!(
            "the stale click did not requeue its restore ({} queued)",
            PEEK_RESTORES_READY.lock().unwrap().len()
        )));
    }
    checks += 1;
    // The stale case's requeued restore has proven its point: the mid-close case counts the queue
    // from empty, and nothing drains it between the two deliveries.
    PEEK_RESTORES_READY.lock().unwrap().clear();

    // Same generation, but the row itself is mid-close: the commit must refuse it, because the
    // window is already leaving. The click did not land, so the restore is requeued here as well.
    let current = close_smoke_request()?;
    if !panel::begin_close_pending(pid, 900_001) {
        return Err(SmokeFailure::Failed(
            "the mid-close row would not arm for the click case".into(),
        ));
    }
    let closing_intent = next_click_intent();
    park_restores(closing_intent, vec![smoke_parked_restore(pid)]);
    deliver_activation_result_for_smoke(current, closing_intent, pid, 900_001, true);
    if CLICK_COMMITTED.load(Ordering::Acquire) == closing_intent {
        return Err(SmokeFailure::Failed(
            "a click on a mid-close row committed".into(),
        ));
    }
    if PEEK_RESTORES_READY.lock().unwrap().len() != 1 {
        return Err(SmokeFailure::Failed(format!(
            "the mid-close click did not requeue its restore ({} queued)",
            PEEK_RESTORES_READY.lock().unwrap().len()
        )));
    }
    checks += 1;
    panel::cancel_close_if_pending(current, pid, 900_001);
    panel::flush_records();
    PEEK_RESTORES_READY.lock().unwrap().clear();
    PARKED_RESTORES.lock().unwrap().clear();
    hide_panel();
    Ok(checks)
}

/// Close results belong to the panel generation that started them, not to the global hover epoch:
/// brushing a neighbour tile may allocate an epoch while this panel intentionally stays on screen,
/// while a real replacement must retire them. The resize case also proves that another item's
/// pending close survives the rebuild and cannot be clicked again.
fn smoke_close_results_follow_panel_generation() -> Result<u32, SmokeFailure> {
    let mut checks = 0;
    *CASE_ROOM_H.lock().unwrap() = Some(7.0 * layout::ROW_H + layout::PANEL_PAD * 2.0 + 16.0);
    *CASE_ROOM_W.lock().unwrap() = Some(layout::LIST_W);
    let longest = "close generation resize row, deliberately far wider than every other row in this case so removing it shrinks the list";
    let titles = [
        "close generation one",
        "close generation two",
        "close generation three",
        "close generation four",
        "close generation five",
        longest,
        "close generation seven",
    ];
    if !dev_show_windows(&titles, DockEdge::Bottom) {
        return Err(SmokeFailure::Failed(
            "the panel did not open for the close-generation case".into(),
        ));
    }
    pump(Duration::from_millis(120));
    let facts = panel::list_facts().ok_or_else(|| {
        SmokeFailure::Failed("the close-generation panel published no facts".into())
    })?;
    if facts.mode != layout::PanelMode::List {
        return Err(SmokeFailure::Failed(format!(
            "the close-generation case did not build a list (mode {:?})",
            facts.mode
        )));
    }
    checks += 1;
    let item_local = |index: usize| -> Result<(f64, f64), SmokeFailure> {
        let facts = panel::list_facts().ok_or_else(|| {
            SmokeFailure::Failed("the close-generation panel lost its facts".into())
        })?;
        let panel = panel::panel_frame().ok_or_else(|| {
            SmokeFailure::Failed("the close-generation panel lost its frame".into())
        })?;
        let item = facts.item_screen.get(index).copied().ok_or_else(|| {
            SmokeFailure::Failed(format!("the close-generation panel has no item {index}"))
        })?;
        Ok((
            item.x + item.w / 2.0 - panel.x,
            item.y + item.h / 2.0 - panel.y,
        ))
    };
    if panel::hit_target(item_local(0)?).is_none() {
        return Err(SmokeFailure::Failed(
            "the first row did not resolve as a click target before its close".into(),
        ));
    }
    checks += 1;

    let pid = std::process::id() as i32;
    let request = close_smoke_request()?;
    if !panel::begin_close_pending(pid, 900_001) {
        return Err(SmokeFailure::Failed(
            "the first close-generation row would not arm".into(),
        ));
    }
    // A neighbour hover allocates a global request while the current panel is deliberately kept
    // on screen. Cancelling that neighbour hover must not invalidate this panel's close result,
    // because the PANEL's generation never changed.
    let screen = primary_screen_bounds_cg();
    deliver_dock_selection_for_smoke(smoke_neighbour_selection(
        pid,
        Rect::new(screen.x + 20.0, screen.max_y() - 56.0, 44.0, 56.0),
    ))?;
    if PENDING_OPEN.lock().unwrap().is_none() {
        return Err(SmokeFailure::Failed(
            "the neighbour hover did not allocate a pending open".into(),
        ));
    }
    deliver_dock_selection_for_smoke(Selection::None)?;
    if PENDING_OPEN.lock().unwrap().is_some() {
        return Err(SmokeFailure::Failed(
            "the cancelled neighbour hover kept its pending open".into(),
        ));
    }
    deliver_close_outcome_for_smoke(request, pid, 900_001, true);
    if panel::visible_card_count() != 6 {
        return Err(SmokeFailure::Failed(format!(
            "a neighbour hover's epoch made the current panel drop its close result ({} items left)",
            panel::visible_card_count()
        )));
    }
    checks += 1;

    if !panel::begin_close_pending(pid, 900_002) {
        return Err(SmokeFailure::Failed(
            "the refusal row would not arm after the first removal".into(),
        ));
    }
    deliver_close_outcome_for_smoke(request, pid, 900_002, false);
    if panel::visible_card_count() != 6
        || panel::close_pending_matching(pid, 900_002) != Some(false)
    {
        return Err(SmokeFailure::Failed(format!(
            "a refused close was not restored ({} items, pending {:?})",
            panel::visible_card_count(),
            panel::close_pending_matching(pid, 900_002)
        )));
    }
    checks += 1;

    let before = panel::panel_frame().ok_or_else(|| {
        SmokeFailure::Failed("the close-generation panel had no frame before the resize".into())
    })?;
    if !panel::begin_close_pending(pid, 900_002) || !panel::begin_close_pending(pid, 900_006) {
        return Err(SmokeFailure::Failed(
            "the two rows for the resize case would not arm".into(),
        ));
    }
    deliver_close_outcome_for_smoke(request, pid, 900_006, true);
    let after = panel::panel_frame().ok_or_else(|| {
        SmokeFailure::Failed("the close-generation panel had no frame after the resize".into())
    })?;
    let shrunk = after.w < before.w - 1.0 || after.h < before.h - 1.0;
    if panel::visible_card_count() != 5 || !shrunk {
        return Err(SmokeFailure::Failed(format!(
            "the long row's removal did not shrink the panel ({} items, {before:?} -> {after:?})",
            panel::visible_card_count()
        )));
    }
    if panel::close_pending_matching(pid, 900_002) != Some(true) {
        return Err(SmokeFailure::Failed(format!(
            "the surviving row lost its pending close across the resize ({:?})",
            panel::close_pending_matching(pid, 900_002)
        )));
    }
    checks += 2;
    if panel::hit_target(item_local(0)?).is_some() {
        return Err(SmokeFailure::Failed(
            "the surviving pending row accepted another click after the resize".into(),
        ));
    }
    checks += 1;

    // A real replacement owns a new panel generation. Results tagged with the old one must be
    // discarded even when the synthetic window identity happens to reappear in the new content.
    if !dev_show_windows(&titles, DockEdge::Bottom) {
        return Err(SmokeFailure::Failed(
            "the replacement panel did not open for the close-generation case".into(),
        ));
    }
    pump(Duration::from_millis(80));
    let replacement_request = close_smoke_request()?;
    if replacement_request == request {
        return Err(SmokeFailure::Failed(
            "the replacement kept the panel generation it was supposed to retire".into(),
        ));
    }
    if !panel::begin_close_pending(pid, 900_002) {
        return Err(SmokeFailure::Failed(
            "the replacement row would not arm".into(),
        ));
    }
    deliver_close_outcome_for_smoke(request, pid, 900_002, true);
    if panel::visible_card_count() != 7 || panel::close_pending_matching(pid, 900_002) != Some(true)
    {
        return Err(SmokeFailure::Failed(format!(
            "a stale accepted close reached the replacement panel ({} items, pending {:?})",
            panel::visible_card_count(),
            panel::close_pending_matching(pid, 900_002)
        )));
    }
    deliver_close_outcome_for_smoke(request, pid, 900_002, false);
    if panel::close_pending_matching(pid, 900_002) != Some(true) {
        return Err(SmokeFailure::Failed(
            "a stale refusal restored the replacement panel's close".into(),
        ));
    }
    deliver_close_outcome_for_smoke(replacement_request, pid, 900_002, false);
    if panel::close_pending_matching(pid, 900_002) != Some(false) {
        return Err(SmokeFailure::Failed(
            "the replacement panel's own refusal did not restore its close".into(),
        ));
    }
    checks += 3;
    hide_panel();
    Ok(checks)
}

/// Closing the last card hides only the panel that became empty. If the pointer is already on the
/// next tile, both phases of that tile's open survive: the not-yet-due pending entry, and the
/// in-flight collection after the pending entry has been consumed.
fn smoke_close_empty_preserves_next_hover() -> Result<u32, SmokeFailure> {
    let mut checks = 0;
    *CASE_ROOM_H.lock().unwrap() = Some(layout::CARD_H + layout::PANEL_PAD * 4.0 + 16.0);
    *CASE_ROOM_W.lock().unwrap() = Some(layout::CARD_W + layout::PANEL_PAD * 4.0);
    let pointer = pointer_in_cg().ok_or_else(|| {
        SmokeFailure::NotRun("the close-empty smoke could not read the pointer".into())
    })?;
    let hover_icon = Rect::new(pointer.0 - 100.0, pointer.1 - 100.0, 200.0, 200.0);
    let pid = std::process::id() as i32;

    // Phase one: B is still inside its open delay when A's last card is committed away.
    if !dev_show_windows(&["close empty pending phase"], DockEdge::Bottom) {
        return Err(SmokeFailure::Failed(
            "the panel did not open for the pending-open preservation case".into(),
        ));
    }
    pump(Duration::from_millis(80));
    let request = close_smoke_request()?;
    deliver_dock_selection_for_smoke(smoke_neighbour_selection(pid, hover_icon))?;
    let pending_request = PENDING_OPEN
        .lock()
        .unwrap()
        .as_ref()
        .map(|open| open.request)
        .ok_or_else(|| SmokeFailure::Failed("the next tile did not enter its open delay".into()))?;
    let global_before = REQUEST.load(Ordering::Acquire);
    if !panel::begin_close_pending(pid, 900_001) {
        return Err(SmokeFailure::Failed(
            "the only card would not arm for the pending-open case".into(),
        ));
    }
    deliver_close_outcome_for_smoke(request, pid, 900_001, true);
    if panel_is_visible() {
        return Err(SmokeFailure::Failed(
            "closing the only card left the empty panel visible".into(),
        ));
    }
    let pending_after = PENDING_OPEN
        .lock()
        .unwrap()
        .as_ref()
        .map(|open| open.request);
    if pending_after != Some(pending_request) || REQUEST.load(Ordering::Acquire) != global_before {
        return Err(SmokeFailure::Failed(format!(
            "the empty close cancelled the next tile's pending open ({pending_after:?}, request {} -> {})",
            global_before,
            REQUEST.load(Ordering::Acquire)
        )));
    }
    checks += 2;
    // Retire this phase through the normal invalidating hide before constructing the next one.
    hide_panel();

    // Phase two: B's open delay has already become an in-flight collection when A empties.
    if !dev_show_windows(&["close empty collection phase"], DockEdge::Bottom) {
        return Err(SmokeFailure::Failed(
            "the panel did not reopen for the collection preservation case".into(),
        ));
    }
    pump(Duration::from_millis(80));
    let request = close_smoke_request()?;
    deliver_dock_selection_for_smoke(smoke_neighbour_selection(pid, hover_icon))?;
    {
        let mut pending = PENDING_OPEN.lock().unwrap();
        let Some(open) = pending.as_mut() else {
            return Err(SmokeFailure::Failed(
                "the next tile did not enter its collection-phase open delay".into(),
            ));
        };
        open.at = Instant::now() - Duration::from_millis(1);
    }
    // `tick` consumes the pending entry and starts the collector, but does not drain that worker's
    // result. The collection is therefore observably in flight at the moment the close commits.
    tick();
    let collect_request = COLLECT_CONTEXT
        .lock()
        .unwrap()
        .as_ref()
        .map(|context| context.request)
        .ok_or_else(|| SmokeFailure::Failed("the next tile's collection did not start".into()))?;
    let global_before = REQUEST.load(Ordering::Acquire);
    if !panel::begin_close_pending(pid, 900_001) {
        return Err(SmokeFailure::Failed(
            "the only card would not arm for the collection case".into(),
        ));
    }
    deliver_close_outcome_for_smoke(request, pid, 900_001, true);
    let collect_after = COLLECT_CONTEXT
        .lock()
        .unwrap()
        .as_ref()
        .map(|context| context.request);
    if collect_after != Some(collect_request) || REQUEST.load(Ordering::Acquire) != global_before {
        return Err(SmokeFailure::Failed(format!(
            "the empty close invalidated the next tile's collection ({collect_after:?}, request {} -> {})",
            global_before,
            REQUEST.load(Ordering::Acquire)
        )));
    }
    checks += 2;
    COLLECT_CONTEXT.lock().unwrap().take();
    hide_panel();
    Ok(checks)
}

/// Tooltip cases that need a constructed room: a sideways scroll, and a removal inside a scrolling
/// list. Both are driven through the panel's own entries (the wheel's `scroll_by` and the close
/// result queue), not through a private shortcut.
fn smoke_tooltip_cases() -> Result<u32, SmokeFailure> {
    let mut checks = 0;
    checks += smoke_tooltip_follows_a_sideways_scroll()?;
    checks += smoke_tooltip_waits_after_a_removal()?;
    hide_panel();
    Ok(checks)
}

/// Two long titles, alternating: every row in the removal case must be truncatable, and the row
/// that takes index 0 afterwards has to be a DIFFERENT title so the check can tell it was re-read.
const REMOVAL_FIRST_TITLE: &str =
    "first row of the removal case, deliberately wider than the whole list row can show";
const REMOVAL_SECOND_TITLE: &str =
    "second row of the removal case, deliberately wider than the whole list row can show";

/// One card in a room narrower than the card's floor width: the row scrolls sideways, so a scroll
/// moves the tooltip's anchor while the hovered title stays under the pointer.
fn smoke_tooltip_follows_a_sideways_scroll() -> Result<u32, SmokeFailure> {
    *CASE_ROOM_H.lock().unwrap() =
        Some(layout::CARD_H + layout::PANEL_PAD * 4.0 + layout::PANEL_MARGIN);
    *CASE_ROOM_W.lock().unwrap() = Some(layout::CARD_MIN_W - 8.0);
    let title = "sideways scroll title that is deliberately far wider than the card can show";
    if !dev_show_windows(&[title], DockEdge::Bottom) {
        return Err(SmokeFailure::Failed(
            "the panel did not open for the sideways tooltip check".into(),
        ));
    }
    pump(Duration::from_millis(120));
    let facts = panel::list_facts()
        .ok_or_else(|| SmokeFailure::Failed("the sideways panel published no facts".into()))?;
    if facts.mode != layout::PanelMode::Row || facts.max_scroll <= 0.0 {
        return Err(SmokeFailure::Failed(format!(
            "the constructed room did not make a sideways-scrolling row (mode {:?}, max_scroll {})",
            facts.mode, facts.max_scroll
        )));
    }
    if !panel::title_is_truncated(0) {
        return Err(SmokeFailure::Failed(
            "the sideways title was not detected as truncated; the follow check cannot decide"
                .into(),
        ));
    }
    let Some(title_rect) = panel::title_rect_for_smoke(0) else {
        return Err(SmokeFailure::Failed(
            "the sideways title box has no screen rectangle".into(),
        ));
    };
    let center = (
        title_rect.x + title_rect.w / 2.0,
        title_rect.y + title_rect.h / 2.0,
    );
    let t0 = Instant::now();
    panel::tick(t0, center);
    panel::tick(
        t0 + crate::dock_preview::decisions::TOOLTIP_DELAY + Duration::from_millis(40),
        center,
    );
    panel::flush_records();
    let Some(before) = panel::tooltip_anchor_for_smoke() else {
        return Err(SmokeFailure::Failed(
            "the sideways tooltip never appeared".into(),
        ));
    };
    if !panel::tooltip_window_visible() {
        return Err(SmokeFailure::Failed(
            "the sideways tooltip window is not visible".into(),
        ));
    }
    // Small enough that the pointer stays inside the same title box, which is what makes this a
    // "same hovered item, moved anchor" case rather than a hover change. The rest clock is aged
    // first, because the scroll re-decides with the real clock while the ticks above did not.
    panel::dev_age_title_hover_for_smoke(
        crate::dock_preview::decisions::TOOLTIP_DELAY + Duration::from_millis(100),
    );
    panel::scroll_by(layout::Axis::X, 8.0);
    panel::flush_records();
    let scrolled = panel::list_facts()
        .ok_or_else(|| SmokeFailure::Failed("the scrolled panel published no facts".into()))?;
    if (scrolled.scroll - 8.0).abs() > 0.01 {
        return Err(SmokeFailure::Failed(format!(
            "the sideways step did not scroll the row (scroll {})",
            scrolled.scroll
        )));
    }
    // The room needed for a sideways row is narrow, so the panel sits at the screen's corner and the
    // tooltip itself is clamped there: the anchor is what proves the window was re-placed against
    // the scrolled item rather than left where the item used to be.
    let Some(after) = panel::tooltip_anchor_for_smoke() else {
        return Err(SmokeFailure::Failed(
            "the scroll took the tooltip down".into(),
        ));
    };
    if !panel::tooltip_window_visible() {
        return Err(SmokeFailure::Failed(
            "the tooltip window is not visible after the scroll".into(),
        ));
    }
    if (before.x - after.x - 8.0).abs() > 0.6 {
        return Err(SmokeFailure::Failed(format!(
            "the tooltip's anchor did not follow the sideways scroll: {before:?} -> {after:?}"
        )));
    }
    Ok(1)
}

/// A scrolling list whose glass is sized by the budget rather than by its rows: closing one row
/// re-lays the SAME panel, which is the path where a stale rest timer could hand the row that takes
/// index 0 an instant tooltip. The row is removed through the same immediate close commit production uses.
fn smoke_tooltip_waits_after_a_removal() -> Result<u32, SmokeFailure> {
    *CASE_ROOM_H.lock().unwrap() = Some(2.0 * layout::ROW_H + layout::PANEL_PAD * 2.0);
    *CASE_ROOM_W.lock().unwrap() = Some(layout::LIST_W);
    // One more window than the default threshold, so the count alone forces the list.
    let titles = [
        REMOVAL_FIRST_TITLE,
        REMOVAL_SECOND_TITLE,
        REMOVAL_FIRST_TITLE,
        REMOVAL_SECOND_TITLE,
        REMOVAL_FIRST_TITLE,
        REMOVAL_SECOND_TITLE,
        REMOVAL_FIRST_TITLE,
    ];
    if !dev_show_windows(&titles, DockEdge::Bottom) {
        return Err(SmokeFailure::Failed(
            "the panel did not open for the removal tooltip check".into(),
        ));
    }
    pump(Duration::from_millis(120));
    let facts = panel::list_facts()
        .ok_or_else(|| SmokeFailure::Failed("the removal panel published no facts".into()))?;
    if facts.mode != layout::PanelMode::List {
        return Err(SmokeFailure::Failed(format!(
            "the removal case did not build a list (mode {:?})",
            facts.mode
        )));
    }
    if !panel::title_is_truncated(0) || !panel::title_is_truncated(1) {
        return Err(SmokeFailure::Failed(
            "the removal case's rows are not truncated; the check cannot decide".into(),
        ));
    }
    let Some(title_rect) = panel::title_rect_for_smoke(0) else {
        return Err(SmokeFailure::Failed(
            "the first row's title box has no screen rectangle".into(),
        ));
    };
    let center = (
        title_rect.x + title_rect.w / 2.0,
        title_rect.y + title_rect.h / 2.0,
    );
    let t0 = Instant::now();
    panel::tick(t0, center);
    panel::tick(
        t0 + crate::dock_preview::decisions::TOOLTIP_DELAY + Duration::from_millis(40),
        center,
    );
    panel::flush_records();
    if !panel::tooltip_window_visible() {
        return Err(SmokeFailure::Failed(
            "the list tooltip never appeared".into(),
        ));
    }
    // Age the rest clock until the tooltip's delay has REALLY elapsed: the ticks above used
    // constructed times, so without this the old timer would still be young here and the check
    // below could pass even if a removal inherited it.
    panel::dev_age_title_hover_for_smoke(
        crate::dock_preview::decisions::TOOLTIP_DELAY + Duration::from_millis(100),
    );
    let pid = std::process::id() as i32;
    let request = close_smoke_request()?;
    if !panel::begin_close_pending(pid, 900_001) {
        return Err(SmokeFailure::Failed(
            "the close was refused for the first row".into(),
        ));
    }
    deliver_close_outcome_for_smoke(request, pid, 900_001, true);
    if panel::visible_card_count() != 6 {
        return Err(SmokeFailure::Failed(format!(
            "the accepted close was not committed before the next tick ({} items left)",
            panel::visible_card_count()
        )));
    }
    let removed_at = Instant::now();
    panel::tick(removed_at, center);
    panel::flush_records();
    if panel::visible_card_count() != 6 {
        return Err(SmokeFailure::Failed(format!(
            "the closed row was not removed ({} items left)",
            panel::visible_card_count()
        )));
    }
    if panel::tooltip_window_visible() {
        return Err(SmokeFailure::Failed(
            "the removal left the removed row's tooltip up".into(),
        ));
    }
    panel::tick(removed_at + Duration::from_millis(60), center);
    if panel::tooltip_window_visible() {
        return Err(SmokeFailure::Failed(
            "the row that took the same index inherited the old rest timer".into(),
        ));
    }
    panel::tick(
        removed_at + crate::dock_preview::decisions::TOOLTIP_DELAY + Duration::from_millis(40),
        center,
    );
    panel::flush_records();
    let (visible, text) = panel::tooltip_state();
    if !visible || text != REMOVAL_SECOND_TITLE {
        return Err(SmokeFailure::Failed(format!(
            "the next row's tooltip did not appear after the full delay (visible {visible}, text {text:?})"
        )));
    }
    Ok(1)
}

/// A threshold change while the panel is on screen: the real runtime entry hides the panel, and
/// the same windows re-open with the other layout.
fn smoke_threshold_change() -> Result<u32, SmokeFailure> {
    hide_panel();
    if !dev_show_synthetic(&["threshold one", "threshold two"]) {
        return Err(SmokeFailure::Failed(
            "the panel did not open for the threshold check".into(),
        ));
    }
    pump(Duration::from_millis(80));
    let row_case = panel::list_facts()
        .ok_or_else(|| SmokeFailure::Failed("the row panel published no facts".into()))?;
    if row_case.mode != layout::PanelMode::Row {
        return Err(SmokeFailure::Failed(
            "two windows did not open as a row".into(),
        ));
    }
    let original = crate::config::CONFIG.read().unwrap().clone();
    let mut changed = original.clone();
    changed.dock_preview.cards_per_row = crate::config::DOCK_CARDS_PER_ROW_MIN;
    let mut checks = 0;
    // The capture epoch has to advance: a frame still in flight for the old layout must not land
    // in a panel built for the new one.
    let epoch_before = crate::thumbnail::current_dock_capture_epoch();
    let hidden = crate::runtime_config::smoke_apply_threshold(&original, &changed);
    pump(Duration::from_millis(120));
    let epoch_after = crate::thumbnail::current_dock_capture_epoch();
    if epoch_after <= epoch_before {
        return Err(SmokeFailure::Failed(
            "the panel was hidden but the capture epoch did not advance".into(),
        ));
    }
    checks += 1;
    if !hidden || panel_is_visible() {
        return Err(SmokeFailure::Failed(
            "the panel stayed open after the threshold changed under it".into(),
        ));
    }
    checks += 1;
    // The same two windows now need the list: the threshold is re-read when the panel opens.
    if !dev_show_synthetic(&["threshold one", "threshold two"]) {
        return Err(SmokeFailure::Failed(
            "the panel did not reopen after the threshold change".into(),
        ));
    }
    pump(Duration::from_millis(80));
    let reopened = panel::list_facts()
        .ok_or_else(|| SmokeFailure::Failed("the reopened panel published no facts".into()))?;
    if reopened.mode != layout::PanelMode::List {
        return Err(SmokeFailure::Failed(format!(
            "with a threshold of {} two windows should open as a list, got {:?}",
            crate::config::DOCK_CARDS_PER_ROW_MIN,
            reopened.mode
        )));
    }
    checks += 1;
    // Restore what the run found, so a failure cannot leave the threshold at its minimum.
    let current = crate::config::CONFIG.read().unwrap().clone();
    let _ = crate::runtime_config::smoke_apply_threshold(&current, &original);
    hide_panel();
    Ok(checks)
}

/// Flip the switch through `runtime_config::apply_config_change`, the path the settings dispatch
/// uses, so the smoke covers the real enable/disable wiring rather than the module's own toggle.
/// Flip the list-mode switch through the same runtime entry the settings row reaches, so the
/// degradation case exercises the change flags, the layout drop and the in-place sync, not just
/// the module's own functions.
fn set_list_mode_through_runtime(
    list_mode: bool,
    source: crate::runtime_config::ConfigChangeSource,
) -> Result<(), SmokeFailure> {
    let old = match crate::config::CONFIG.read() {
        Ok(config) => config.clone(),
        Err(_) => {
            return Err(SmokeFailure::Failed(
                "the configuration could not be read for the list-mode switch".into(),
            ))
        }
    };
    let mut new = old.clone();
    new.dock_preview.list_mode = list_mode;
    // Publish before applying, in the threshold smoke's commit order: the apply path reads the
    // live configuration for everything except the flag diff itself, so a panel that reopens
    // after the layout drop must already see the new value.
    if let Ok(mut config) = crate::config::CONFIG.write() {
        config.dock_preview.list_mode = list_mode;
    }
    crate::runtime_config::apply_config_change(&old, &new, source);
    Ok(())
}

fn set_switch_through_runtime(
    enabled: bool,
    source: crate::runtime_config::ConfigChangeSource,
) -> Result<(), SmokeFailure> {
    let old = match crate::config::CONFIG.read() {
        Ok(config) => config.clone(),
        Err(_) => {
            return Err(SmokeFailure::Failed(
                "the configuration could not be read for the runtime switch".into(),
            ))
        }
    };
    let mut new = old.clone();
    new.dock_preview.enabled = enabled;
    // `Startup` is the source that makes the runtime entry seed the switch from the config
    // snapshot; the settings page uses `Settings` and the same branch. The smoke child runs before
    // the app's own startup apply, so this is also what starts the observer for the first check.
    crate::runtime_config::apply_config_change(&old, &new, source);
    Ok(())
}

/// Leave the feature off again after the smoke, so a failed run cannot leave the switch on.
pub(crate) fn smoke_cleanup() {
    let _ = set_switch_through_runtime(false, crate::runtime_config::ConfigChangeSource::Settings);
    if let Some(original) = SMOKE_ORIGINAL_DOCK_ENABLED.lock().unwrap().take() {
        if let Ok(mut config) = crate::config::CONFIG.write() {
            config.dock_preview.enabled = original;
        }
    }
    if let Some(threshold) = SMOKE_ORIGINAL_THRESHOLD.lock().unwrap().take() {
        if let Ok(mut config) = crate::config::CONFIG.write() {
            config.dock_preview.cards_per_row = threshold;
        }
    }
    if let Some(list_mode) = SMOKE_ORIGINAL_LIST_MODE.lock().unwrap().take() {
        if let Ok(mut config) = crate::config::CONFIG.write() {
            config.dock_preview.list_mode = list_mode;
        }
    }
}

unsafe fn control_window(title: &str) -> *mut AnyObject {
    let panel: *mut AnyObject = msg_send![class!(NSWindow), alloc];
    let panel: *mut AnyObject = msg_send![
        panel,
        initWithContentRect: objc2_foundation::NSRect::new(
            objc2_foundation::NSPoint::new(240.0, 240.0),
            objc2_foundation::NSSize::new(420.0, 320.0)
        ),
        styleMask: 3u64, // titled | closable
        backing: 2u64,
        defer: false
    ];
    if panel.is_null() {
        return panel;
    }
    let _: () = msg_send![panel, setReleasedWhenClosed: false];
    let ns_title = make_nsstring(title);
    let _: () = msg_send![panel, setTitle: ns_title];
    crate::ffi::release_obj(ns_title);
    let _: () = msg_send![panel, orderFrontRegardless];
    panel
}

fn pump(duration: Duration) {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        unsafe { crate::ffi::CFRunLoopRunInMode(crate::event_tap::kCFRunLoopDefaultMode, 0.02, 1) };
    }
}

/// The real pointer in top-left screen coordinates. `NSEvent.mouseLocation` is AppKit's live
/// pointer (bottom-left global); the hardware-only CGEvent source can lag a synthetic move.
/// The number of active displays, from the display server (0 in a truly headless session).
fn active_display_count() -> u32 {
    let mut count: u32 = 0;
    let status = unsafe { crate::ffi::CGGetActiveDisplayList(0, std::ptr::null_mut(), &mut count) };
    if status == 0 {
        count
    } else {
        0
    }
}

pub(crate) fn pointer_in_cg() -> Option<(f64, f64)> {
    unsafe {
        let point: objc2_foundation::NSPoint = msg_send![class!(NSEvent), mouseLocation];
        let height = primary_screen_bounds_cg().h;
        if height <= 0.0 {
            return None;
        }
        Some((point.x, height - point.y))
    }
}

fn primary_screen_bounds_cg() -> Rect {
    unsafe {
        let screens: *mut AnyObject = msg_send![class!(NSScreen), screens];
        if screens.is_null() {
            return Rect::new(0.0, 0.0, 1470.0, 956.0);
        }
        let count: usize = msg_send![screens, count];
        if count == 0 {
            return Rect::new(0.0, 0.0, 1470.0, 956.0);
        }
        let screen: *mut AnyObject = msg_send![screens, objectAtIndex: 0usize];
        let frame: objc2_foundation::NSRect = msg_send![screen, frame];
        Rect::new(
            frame.origin.x,
            frame.origin.y,
            frame.size.width,
            frame.size.height,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ax_window_scan_complete, click_action_plan, commit_click_candidate,
        quick_quit_commit_within_deadline, settings_origin_still_key, store_dock_click_config,
        take_collect_context, underlay_activation_target, unresolved_failed_handoff,
        window_state_scan_needed, ClickActionPlan, PeekRestore, PeekTarget, Underlay,
    };
    use crate::dock_preview::dock_click::DockClickCandidate;
    use crate::dock_preview::layout::{DockEdge, Rect};
    use crate::window_collector::AxWindowStateScan;

    #[test]
    fn a_tile_hit_lane_dies_when_the_dock_edge_or_screen_changes() {
        let screen = Rect::new(0.0, 0.0, 1470.0, 956.0);
        let tile = Rect::new(700.0, 895.0, 44.0, 45.0);
        let list = Rect::new(35.0, 890.0, 1400.0, 56.0);
        let hit = super::TileHit {
            tile,
            edge: DockEdge::Bottom,
            lane: crate::dock_preview::layout::open_tile_lane(DockEdge::Bottom, tile, list, screen),
            screen: Some(screen),
        };
        let dock = super::DockState {
            list: Some(list),
            list_at: None,
            screen: Some(screen),
            edge: Some(DockEdge::Bottom),
            revealed: true,
        };
        // This point is outside the AX tile but inside the bottom lane, and it is valid only for
        // the bottom-Dock sample the lane was built from.
        let point = (722.0, 950.0);
        assert!(hit.contains_current(point, dock));
        assert!(!hit.contains_current(
            point,
            super::DockState {
                edge: Some(DockEdge::Left),
                ..dock
            }
        ));
        assert!(!hit.contains_current(
            point,
            super::DockState {
                screen: Some(Rect::new(1470.0, 0.0, 1470.0, 956.0)),
                ..dock
            }
        ));
    }

    fn restore_with_handoff(
        handoff_from: Option<PeekTarget>,
        requested_at: std::time::Instant,
    ) -> PeekRestore {
        PeekRestore {
            tried_in_this_callback: false,
            peeked: PeekTarget { pid: 20, wid: 200 },
            origin: 10,
            focused_window: Some(100),
            underlay: None,
            underlay_started_at: None,
            underlay_observed_at: None,
            underlay_settled_at: None,
            target_was_front: false,
            handoff_from,
            target_raise_generation: Some(1),
            requested_at,
        }
    }

    #[test]
    fn only_an_unexpired_failed_handoff_defers_a_new_first_peek() {
        let now = std::time::Instant::now();
        let handoff = PeekTarget { pid: 30, wid: 300 };
        assert!(unresolved_failed_handoff(
            &[restore_with_handoff(
                Some(handoff),
                now - std::time::Duration::from_millis(1),
            )],
            now
        )
        .is_some());
        assert!(unresolved_failed_handoff(&[restore_with_handoff(None, now)], now).is_none());
        // Expiry is not terminal by itself: the restore queue still owes the handoff one final
        // decision, so a new first peek must keep waiting until that request actually leaves.
        assert!(unresolved_failed_handoff(
            &[restore_with_handoff(
                Some(handoff),
                now - crate::dock_preview::peek::RESTORE_RETRY_WINDOW
                    - std::time::Duration::from_millis(1),
            )],
            now
        )
        .is_some());
    }

    #[test]
    fn a_settings_origin_must_still_be_the_exact_key_window_before_a_first_peek() {
        // External origins and retargets do not depend on the settings key state.
        assert!(settings_origin_still_key(false, 20, 99, Some(200), None));
        assert!(settings_origin_still_key(true, 99, 99, Some(300), None));
        // The same own PID is not enough: the exact captured settings window must still be key.
        assert!(settings_origin_still_key(
            false,
            99,
            99,
            Some(300),
            Some(300)
        ));
        assert!(!settings_origin_still_key(
            false,
            99,
            99,
            Some(300),
            Some(301)
        ));
        assert!(!settings_origin_still_key(false, 99, 99, Some(300), None));
        assert!(!settings_origin_still_key(false, 99, 99, None, None));
    }

    #[test]
    fn only_the_same_live_underlay_instance_is_reactivated_before_settings() {
        let peeked = PeekTarget { pid: 10, wid: 11 };
        let underlay = Underlay {
            pid: 20,
            wid: 21,
            process_start_time_us: 777,
        };
        assert_eq!(
            underlay_activation_target(99, 99, peeked, Some(underlay), Some(777)),
            Some((20, 21))
        );
        // Ordinary external origins already restore their own place in the order.
        assert_eq!(
            underlay_activation_target(20, 99, peeked, Some(underlay), Some(777)),
            None
        );
        // The exact same window needs no repair. Another window of the same application still
        // does: activation equality does not restore the ordering between two sibling windows.
        assert_eq!(
            underlay_activation_target(
                99,
                99,
                peeked,
                Some(Underlay {
                    pid: 10,
                    wid: 11,
                    ..underlay
                }),
                Some(777)
            ),
            None
        );
        assert_eq!(
            underlay_activation_target(
                99,
                99,
                peeked,
                Some(Underlay {
                    pid: 10,
                    wid: 21,
                    ..underlay
                }),
                Some(777)
            ),
            Some((10, 21))
        );
        // PID reuse or a restarted process is not the instance that owned the captured ordering.
        assert_eq!(
            underlay_activation_target(99, 99, peeked, Some(underlay), Some(778)),
            None
        );
        assert_eq!(
            underlay_activation_target(99, 99, peeked, Some(underlay), None),
            None
        );
    }

    #[test]
    fn restoration_takes_precedence_over_the_frontmost_action() {
        assert_eq!(
            click_action_plan(true, 1, true, Some(2)),
            ClickActionPlan::RestoreMinimized
        );
        assert_eq!(
            click_action_plan(false, 2, true, Some(1)),
            ClickActionPlan::RestoreMinimized
        );
        assert_eq!(
            click_action_plan(true, 1, true, Some(0)),
            ClickActionPlan::HideFrontmost
        );
        assert_eq!(
            click_action_plan(true, 2, false, Some(0)),
            ClickActionPlan::MinimizeFrontmost
        );
        assert_eq!(
            click_action_plan(false, 2, false, Some(0)),
            ClickActionPlan::None
        );
    }

    #[test]
    fn window_state_scans_are_skipped_for_a_pure_hide_but_required_for_restore_or_minimize() {
        assert!(!window_state_scan_needed(false, 1));
        assert!(!window_state_scan_needed(false, 0));
        assert!(window_state_scan_needed(true, 0));
        assert!(window_state_scan_needed(false, 2));
    }

    #[test]
    fn candidate_validation_and_enqueue_are_one_settings_commit() {
        store_dock_click_config(true, "hide", false, false);
        let settings_generation =
            super::CLICK_SETTINGS_GENERATION.load(std::sync::atomic::Ordering::Acquire);
        let candidate = DockClickCandidate {
            session: 1,
            pid: 4242,
            bundle: "test.bundle".to_string(),
            identity_key: "test.bundle".to_string(),
            process_start_time_us: Some(1),
            anchor_window: Some(7),
            was_frontmost: true,
            tile_generation: 1,
            settings_generation,
            down_timestamp_ns: 1,
        };
        super::CLICK_CANDIDATES.lock().unwrap().clear();

        // Hold the commit mutex and enqueue from another thread. If validation/enqueue ever leaves
        // that mutex again, this candidate lands while a settings invalidation may be in progress --
        // exactly the torn commit this regression test pins. The helper is used directly so the test
        // never posts an AppKit event from a headless test process.
        let commit_guard = super::CLICK_COMMIT_LOCK.lock().unwrap();
        let worker = std::thread::spawn(move || commit_click_candidate(candidate));
        std::thread::sleep(std::time::Duration::from_millis(30));
        assert!(super::CLICK_CANDIDATES.lock().unwrap().is_empty());
        drop(commit_guard);
        assert!(worker.join().unwrap());
        assert_eq!(super::CLICK_CANDIDATES.lock().unwrap().len(), 1);

        super::apply_dock_click_config_change(false, "off", false, false);
        assert!(super::CLICK_CANDIDATES.lock().unwrap().is_empty());
        store_dock_click_config(false, "off", false, false);
    }

    #[test]
    fn a_finished_collection_consumes_only_its_own_context() {
        let context = |request| {
            let tile = Rect::new(1.0, 2.0, 3.0, 4.0);
            super::CollectContext {
                request,
                bundle: "com.example.App".to_string(),
                hit: super::TileHit {
                    tile,
                    edge: DockEdge::Bottom,
                    lane: tile,
                    screen: None,
                },
                visible: Rect::new(0.0, 0.0, 100.0, 100.0),
                dev: false,
                pid: 42,
            }
        };
        *super::COLLECT_CONTEXT.lock().unwrap() = Some(context(7));
        assert!(take_collect_context(8).is_none());
        assert!(super::COLLECT_CONTEXT.lock().unwrap().is_some());
        assert_eq!(take_collect_context(7).map(|context| context.pid), Some(42));
        assert!(super::COLLECT_CONTEXT.lock().unwrap().is_none());

        // The ordering is the regression itself: the context must be consumed before either early
        // result path, or an excluded/windowless app leaves it behind as a permanent "switch" tile.
        let source = include_str!("mod.rs");
        let drain = source
            .split("fn drain_results()")
            .nth(1)
            .expect("drain_results exists");
        let drain_end = drain
            .find(
                "
}
",
            )
            .expect("drain_results ends")
            + 3;
        let drain = &drain[..drain_end];
        let consume = drain
            .find("take_collect_context(request)")
            .expect("the result consumes its context");
        let failed = drain
            .find("collection returned nothing")
            .expect("the failure path exists");
        let empty = drain
            .find("app has no previewable windows")
            .expect("the empty path exists");
        assert!(consume < failed && consume < empty);

        // A newer hover retires a still-running collection's tile as close-grace ground. Otherwise
        // sliding from one icon to the next can keep the old panel alive on the previous collection's
        // anchor even though its result can no longer be applied.
        let tick = source.split("fn tick()").nth(1).expect("tick exists");
        assert!(
            tick.contains("event_is_current(context.request, current_request)"),
            "the close exception must only follow the current collection"
        );
    }

    #[test]
    fn departure_hides_and_collection_misses_keep_the_same_hover_retryable() {
        let source = include_str!("mod.rs");
        let tick = source.split("fn tick()").nth(1).expect("tick exists");
        assert!(
            tick.contains("CloseDecision::HideNow => hide_panel_preserving_open()"),
            "a departure close must not retire a replacement hover that is still retrying"
        );
        let fade = tick
            .split("CloseDecision::Fade")
            .nth(1)
            .expect("fade arm exists");
        let fade_arm = &fade[..fade.len().min(500)];
        assert!(
            fade_arm.contains("hide_panel_preserving_open();"),
            "the Reduce Motion instant departure close must use the same preserving hide"
        );

        let drain = source
            .split("fn drain_results()")
            .nth(1)
            .expect("drain_results exists");
        let retry = drain
            .find("StaleCollectionAction::RetryOpen")
            .expect("a collection-finish miss has a retry branch");
        let pending = drain
            .find("PENDING_OPEN")
            .expect("the retry branch recreates a pending open");
        assert!(
            retry < pending,
            "the same-selection collection miss must re-arm the open instead of dropping it"
        );
    }

    #[test]
    fn quick_quit_commit_deadline_is_revalidated_after_the_commit_lock() {
        assert!(quick_quit_commit_within_deadline(3_000_000, 3_000_000));
        assert!(!quick_quit_commit_within_deadline(3_000_001, 3_000_000));
    }

    #[test]
    fn incomplete_ax_discovery_is_unknown_not_zero_minimized_windows() {
        let scan = |windows, discovery_incomplete| AxWindowStateScan {
            windows,
            discovery_incomplete,
        };
        let complete = scan(
            vec![(7u32, "window".to_string(), false, false, false)],
            false,
        );
        assert!(ax_window_scan_complete(Some(&complete)));

        let read_failed = scan(
            vec![(7u32, "window".to_string(), false, true, false)],
            false,
        );
        assert!(!ax_window_scan_complete(Some(&read_failed)));

        // The scan-level case: the WindowServer named a window no AX source accounted for, or
        // AXChildren failed while it was needed. Even when the entries that did come back have
        // valid minimized bits, the missing window means the count is unknown rather than zero.
        let incomplete_discovery = scan(
            vec![(7u32, "window".to_string(), false, false, true)],
            false,
        );
        assert!(!ax_window_scan_complete(Some(&incomplete_discovery)));

        // Empty is not self-describing: the scan-level bit is what separates a confirmed zero from
        // a scan that broke down before it could know. This is why the click path carries a scan
        // result rather than only a vector of windows.
        let confirmed_zero = scan(Vec::new(), false);
        assert!(ax_window_scan_complete(Some(&confirmed_zero)));
        let unknown_zero = scan(Vec::new(), true);
        assert!(!ax_window_scan_complete(Some(&unknown_zero)));
        assert!(!ax_window_scan_complete(None));
    }

    #[test]
    fn a_newer_click_adopts_the_restores_an_older_click_parked() {
        use super::{
            park_restores, unpark_restores, PeekRestore, CLICK_COMMITTED, PARKED_RESTORES,
        };
        use std::time::Instant;

        fn restore(origin: i32) -> PeekRestore {
            PeekRestore {
                tried_in_this_callback: false,
                peeked: super::PeekTarget { pid: 10, wid: 11 },
                origin,
                focused_window: None,
                underlay: None,
                underlay_started_at: None,
                underlay_observed_at: None,
                underlay_settled_at: None,
                target_was_front: false,
                handoff_from: None,
                target_raise_generation: None,
                requested_at: Instant::now(),
            }
        }

        // The regression: the first click parks the only restore its paused peek owes, and the
        // second click pauses nothing of its own because the peek is already apart. The newer
        // click must take the older one's restores over, so its own failed validation still has
        // them to put back. Dropping them instead (the bug) orphaned the restore the moment the
        // older result was skipped as superseded, and the peeked window stayed in front.
        park_restores(1, vec![restore(100)]);
        park_restores(2, Vec::new());
        assert!(
            unpark_restores(1).is_empty(),
            "the older intent no longer owns the restore"
        );
        let adopted = unpark_restores(2);
        assert_eq!(adopted.len(), 1, "the newer click adopted the restore");
        assert_eq!(adopted[0].origin, 100);

        // A click older than a committed one still drops on the way in: its restore would undo a
        // switch the user already made.
        CLICK_COMMITTED.store(5, std::sync::atomic::Ordering::Release);
        park_restores(3, vec![restore(200)]);
        assert!(PARKED_RESTORES.lock().unwrap().is_empty());
        assert!(unpark_restores(3).is_empty());
        CLICK_COMMITTED.store(0, std::sync::atomic::Ordering::Release);
        PARKED_RESTORES.lock().unwrap().clear();
    }
}

#[cfg(test)]
mod smoke_tests {
    use crate::smoke_verdict::smoke_runner;

    /// Run the real Dock preview panel in a child process and assert what it owns.
    // SMOKE_CELL=M2
    // SMOKE_DISTURBS=focus
    #[test]
    #[ignore]
    fn dock_preview_smoke() {
        smoke_runner!("dock_preview_smoke", 1, {
            // Both budgets are CONSTRUCTED, so neither case depends on the display. The list needs a
            // two-row viewport (`2*ROW_H` plus the glass padding plus the layout margin), reached by
            // scrolling. The card case needs a width under six cards at their floor width
            // (`4*CARD_MIN_W`) so they wrap, and a room shorter than the wrapped stack so it scrolls.
            // Exactly a two-row viewport: the glass the layout makes is the budget, and only its
            // padding comes off the viewport, so the budget is `2*ROW_H + 2*PAD`.
            let room_h = format!(
                "--smoke-dock-room-h={}",
                2.0 * crate::dock_preview::layout::ROW_H
                    + 2.0 * crate::dock_preview::layout::PANEL_PAD
            );
            let room_w = format!(
                "--smoke-dock-room-w={}",
                4.0 * crate::dock_preview::layout::CARD_MIN_W
                    + crate::dock_preview::layout::PANEL_MARGIN
            );
            // Shorter than two wrapped card rows: the grid has to scroll to be complete.
            let row_h = format!(
                "--smoke-dock-row-room-h={}",
                crate::dock_preview::layout::CARD_H
                    + crate::dock_preview::layout::PANEL_PAD * 4.0
                    + crate::dock_preview::layout::PANEL_MARGIN
            );
            crate::smoke_verdict::run_smoke_child(
                "dock_preview_smoke",
                &["--smoke-dock-preview", &room_h, &room_w, &row_h],
            );
        });
    }
}
