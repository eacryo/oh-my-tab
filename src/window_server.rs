//! Minimal adapter for WindowServer lifecycle notifications.
//!
//! This layer only registers lifecycle/focus notifications and forwards events; the existing
//! snapshot collector remains authoritative for window data.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

use objc2::runtime::AnyObject;
use objc2::{msg_send, sel};

use crate::skylight;
use crate::{log_debug, log_info, CONTROLLER};

const WINDOW_CREATED: u32 = 811;
const WINDOW_DESTROYED: u32 = 804;
const WINDOW_FOCUSED: u32 = 808;
const WINDOW_MOVED: u32 = 806;
const WINDOW_RESIZED: u32 = 807;
const WINDOW_JOINED_SPACE: u32 = 1325;
const WINDOW_LEFT_SPACE: u32 = 1326;
const SPACE_TOPOLOGY_CHANGED: u32 = 1329;
const SPACE_TRANSITION_CHANGED: u32 = 1401;

type NotifyCallback = unsafe extern "C" fn(
    event: u32,
    data: *const c_void,
    data_length: usize,
    context: *mut c_void,
    connection: i32,
);
type RegisterNotifyFn = unsafe extern "C" fn(
    connection: i32,
    callback: NotifyCallback,
    event: u32,
    context: *mut c_void,
) -> i32;
type RequestNotificationsFn =
    unsafe extern "C" fn(connection: i32, window_list: *mut u32, window_count: i32) -> i32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WindowServerEvent {
    Created,
    Destroyed(u32),
    /// A window became focused. The `Instant` is captured when the WindowServer reported it, not
    /// when it is processed: the event crosses a bridge thread and a main-thread queue, and a
    /// notification older than a raise request must not be taken as that request's arrival.
    Focused(u32, Instant),
    GeometryChanged(u32),
    SpaceMembership {
        space_id: u64,
        window_id: u32,
        joined: bool,
    },
    SpaceTopologyChanged,
}

struct ActivationState {
    activated_at: Instant,
    until: Instant,
    focus_bumped: bool,
    raise_tail: HashSet<u32>,
    own_target: Option<u32>,
}

#[derive(Clone, Copy)]
struct OwnFocusIntent {
    pid: i32,
    window_id: u32,
    at: Instant,
}

static STARTED: AtomicBool = AtomicBool::new(false);
static DELIVERY_SCHEDULED: AtomicBool = AtomicBool::new(false);
static SUBSCRIPTION_FAILURE_LOGGED: AtomicBool = AtomicBool::new(false);
static SPACE_MEMBERSHIP_TRACKING_AVAILABLE: AtomicBool = AtomicBool::new(false);
static SPACE_MEMBERSHIP_REGISTRATIONS_OK: AtomicBool = AtomicBool::new(false);
static DROPPED_EVENTS: AtomicU64 = AtomicU64::new(0);
static SPACE_EVIDENCE_DISCONTINUITY: AtomicBool = AtomicBool::new(false);
static EVENT_TX: OnceLock<flume::Sender<WindowServerEvent>> = OnceLock::new();
static MAIN_EVENTS: LazyLock<Mutex<VecDeque<WindowServerEvent>>> =
    LazyLock::new(|| Mutex::new(VecDeque::new()));
const EVENT_CHANNEL_CAPACITY: usize = 64;
const MAIN_EVENT_CAPACITY: usize = 128;
static ACTIVATIONS: LazyLock<Mutex<HashMap<i32, ActivationState>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static OWN_FOCUS_INTENT: LazyLock<Mutex<Option<OwnFocusIntent>>> =
    LazyLock::new(|| Mutex::new(None));
// Keep the observation index separate from the display list so CG windows temporarily omitted
// by AX can still be resolved back to their owner PID.
#[derive(Default)]
struct WindowRegistry {
    by_pid: HashMap<i32, HashSet<u32>>,
    by_window: HashMap<u32, i32>,
}

static WINDOW_REGISTRY: LazyLock<Mutex<WindowRegistry>> =
    LazyLock::new(|| Mutex::new(WindowRegistry::default()));

const OWNER_HISTORY_TTL: Duration = Duration::from_secs(30);
static WINDOW_OWNER_HISTORY: LazyLock<Mutex<HashMap<u32, (i32, Instant)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn registry_from_subscriptions(subscriptions: &[(u32, i32)]) -> WindowRegistry {
    let mut by_window = HashMap::new();
    for &(window_id, pid) in subscriptions {
        if window_id != 0 && pid > 0 {
            by_window.entry(window_id).or_insert(pid);
        }
    }
    let mut registry = WindowRegistry {
        by_pid: HashMap::new(),
        by_window,
    };
    for (&window_id, &pid) in &registry.by_window {
        registry.by_pid.entry(pid).or_default().insert(window_id);
    }
    registry
}

// The connection ID is loaded and cached centrally in skylight.rs; this module's
// interface signatures want it as i32.
static MAIN_CONNECTION: LazyLock<Option<i32>> =
    LazyLock::new(|| skylight::cgs_main_connection().map(|c| c as i32));

static REGISTER_NOTIFY: LazyLock<Option<RegisterNotifyFn>> = LazyLock::new(|| unsafe {
    skylight::load_private_symbol(skylight::SKYLIGHT_PATH, "SLSRegisterConnectionNotifyProc")
});

static REQUEST_NOTIFICATIONS: LazyLock<Option<RequestNotificationsFn>> = LazyLock::new(|| unsafe {
    skylight::load_private_symbol(skylight::SKYLIGHT_PATH, "SLSRequestNotificationsForWindows")
});

unsafe extern "C" fn window_server_callback(
    event: u32,
    data: *const c_void,
    data_length: usize,
    context: *mut c_void,
    connection: i32,
) {
    crate::callback_guard::void("window_server_callback", || unsafe {
        window_server_callback_inner(event, data, data_length, context, connection);
    });
}

unsafe fn window_server_callback_inner(
    event: u32,
    data: *const c_void,
    data_length: usize,
    _context: *mut c_void,
    _connection: i32,
) {
    let event = match event {
        WINDOW_JOINED_SPACE | WINDOW_LEFT_SPACE => {
            let Some((space_id, window_id)) = read_space_membership(data, data_length) else {
                return;
            };
            WindowServerEvent::SpaceMembership {
                space_id,
                window_id,
                joined: event == WINDOW_JOINED_SPACE,
            }
        }
        SPACE_TOPOLOGY_CHANGED | SPACE_TRANSITION_CHANGED => {
            WindowServerEvent::SpaceTopologyChanged
        }
        WINDOW_CREATED => WindowServerEvent::Created,
        WINDOW_DESTROYED | WINDOW_FOCUSED | WINDOW_MOVED | WINDOW_RESIZED => {
            let Some(window_id) = read_window_id(data, data_length) else {
                return;
            };
            match event {
                WINDOW_DESTROYED => WindowServerEvent::Destroyed(window_id),
                WINDOW_FOCUSED => WindowServerEvent::Focused(window_id, Instant::now()),
                _ => WindowServerEvent::GeometryChanged(window_id),
            }
        }
        _ => return,
    };
    if let Some(sender) = EVENT_TX.get() {
        // WindowServer callbacks must never wait for the bridge thread. Lifecycle refreshes
        // provide a later authoritative snapshot if a low-value duplicate is dropped.
        if let Err(flume::TrySendError::Full(dropped_event)) = sender.try_send(event) {
            if matches!(
                dropped_event,
                WindowServerEvent::SpaceMembership { .. } | WindowServerEvent::SpaceTopologyChanged
            ) {
                SPACE_EVIDENCE_DISCONTINUITY.store(true, Ordering::Release);
            }
            let dropped = DROPPED_EVENTS.fetch_add(1, Ordering::Relaxed) + 1;
            if dropped == 1 || dropped.is_multiple_of(64) {
                log_debug!("[windows] event bridge queue full; dropped={}", dropped);
            }
        }
    }
}

unsafe fn read_space_membership(data: *const c_void, data_length: usize) -> Option<(u64, u32)> {
    if data.is_null() {
        return None;
    }
    let payload = std::slice::from_raw_parts(data.cast::<u8>(), data_length);
    decode_space_membership_payload(payload)
}

fn decode_space_membership_payload(payload: &[u8]) -> Option<(u64, u32)> {
    if payload.len() < std::mem::size_of::<u64>() + std::mem::size_of::<u32>() {
        return None;
    }
    let space_id = u64::from_ne_bytes(payload[..8].try_into().ok()?);
    let window_id = u32::from_ne_bytes(payload[8..12].try_into().ok()?);
    (space_id != 0 && window_id != 0).then_some((space_id, window_id))
}

unsafe fn read_window_id(data: *const c_void, data_length: usize) -> Option<u32> {
    if data.is_null() || data_length < std::mem::size_of::<u32>() {
        return None;
    }
    Some(std::ptr::read_unaligned(data.cast::<u32>()))
}

pub(crate) fn start() {
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let Some(connection) = *MAIN_CONNECTION else {
        log_info!("WindowServer lifecycle notifications unavailable: no SkyLight connection");
        STARTED.store(false, Ordering::Release);
        return;
    };
    let Some(register) = *REGISTER_NOTIFY else {
        log_info!("WindowServer lifecycle notifications unavailable: missing registration symbol");
        STARTED.store(false, Ordering::Release);
        return;
    };
    let Some(request) = *REQUEST_NOTIFICATIONS else {
        log_info!("WindowServer lifecycle notifications unavailable: missing subscription symbol");
        STARTED.store(false, Ordering::Release);
        return;
    };

    let (sender, receiver) = flume::bounded(EVENT_CHANNEL_CAPACITY);
    let _ = EVENT_TX.set(sender);
    let mut joined_space_registered = false;
    let mut left_space_registered = false;
    for event in [
        WINDOW_CREATED,
        WINDOW_DESTROYED,
        WINDOW_FOCUSED,
        WINDOW_MOVED,
        WINDOW_RESIZED,
        WINDOW_JOINED_SPACE,
        WINDOW_LEFT_SPACE,
        SPACE_TOPOLOGY_CHANGED,
        SPACE_TRANSITION_CHANGED,
    ] {
        let result = unsafe {
            register(
                connection,
                window_server_callback,
                event,
                std::ptr::null_mut(),
            )
        };
        if result != 0 {
            log_info!(
                "WindowServer lifecycle registration failed: event={} status={}",
                event,
                result
            );
        } else if event == WINDOW_JOINED_SPACE {
            joined_space_registered = true;
        } else if event == WINDOW_LEFT_SPACE {
            left_space_registered = true;
        }
    }
    let registrations_ok = joined_space_registered && left_space_registered;
    SPACE_MEMBERSHIP_REGISTRATIONS_OK.store(registrations_ok, Ordering::Release);
    SPACE_MEMBERSHIP_TRACKING_AVAILABLE.store(registrations_ok, Ordering::Release);
    log_debug!(
        "WindowServer Space membership registration: joined={} left={}",
        joined_space_registered,
        left_space_registered
    );

    std::thread::Builder::new()
        .name("window-server-events".into())
        .spawn(move || {
            crate::performance::set_current_thread_qos(crate::performance::ThreadQos::Utility);
            while let Ok(event) = receiver.recv() {
                enqueue_main_event(event);
                schedule_main_delivery();
            }
        })
        .expect("spawn window-server event bridge");

    // Keep the function pointer read explicit so a missing subscription symbol cannot silently
    // degrade after registration succeeds.
    let _ = request;
    log_debug!("WindowServer lifecycle notifications started");
}

/// Coalesce WindowServer events into a bounded main-thread queue.
fn enqueue_main_event(event: WindowServerEvent) {
    let mut events = MAIN_EVENTS.lock().unwrap();
    match event {
        WindowServerEvent::Created => {
            if events
                .iter()
                .any(|queued| matches!(queued, WindowServerEvent::Created))
            {
                return;
            }
        }
        WindowServerEvent::Destroyed(window_id) => {
            // Destruction is terminal for this window; stale focus or geometry refreshes cannot
            // supersede it within the same drain batch.
            events.retain(|queued| {
                !matches!(queued, WindowServerEvent::GeometryChanged(id) if *id == window_id)
            });
        }
        WindowServerEvent::Focused(window_id, _) => {
            if events.iter().any(
                |queued| matches!(queued, WindowServerEvent::Destroyed(id) if *id == window_id),
            ) {
                return;
            }
            // Focus events are ownership transitions, not state snapshots: coalescing B -> A -> B
            // in any form loses either the move away or the order of the two B events. Keep every
            // focused event in the order the WindowServer reported it.
        }
        WindowServerEvent::GeometryChanged(window_id) => {
            if events.iter().any(
                |queued| matches!(queued, WindowServerEvent::Destroyed(id) if *id == window_id),
            ) {
                return;
            }
            if events.iter().any(
                |queued| matches!(queued, WindowServerEvent::GeometryChanged(id) if *id == window_id),
            ) {
                return;
            }
        }
        WindowServerEvent::SpaceMembership { .. } | WindowServerEvent::SpaceTopologyChanged => {}
    }

    if events.len() >= MAIN_EVENT_CAPACITY {
        // Keep destruction events preferentially; drop the oldest non-terminal event first.
        if let Some(index) = events
            .iter()
            .position(|queued| !matches!(queued, WindowServerEvent::Destroyed(_)))
        {
            if matches!(
                events[index],
                WindowServerEvent::SpaceMembership { .. } | WindowServerEvent::SpaceTopologyChanged
            ) {
                SPACE_EVIDENCE_DISCONTINUITY.store(true, Ordering::Release);
            }
            events.remove(index);
        } else {
            events.pop_front();
        }
    }
    events.push_back(event);
}

/// Record a switcher-initiated target focus so its following 808 is not mistaken for
/// an external activation.
pub(crate) fn note_own_focus(pid: i32, window_id: u32) {
    *OWN_FOCUS_INTENT.lock().unwrap() = Some(OwnFocusIntent {
        pid,
        window_id,
        at: Instant::now(),
    });
}

/// Start activation focus state: the first 808 is the real focus and later windows in the
/// activation snapshot are treated as the raise tail.
pub(crate) fn begin_activation(pid: i32, window_ids: &[u32], activated_at: Instant) {
    let own_target = {
        let mut intent = OWN_FOCUS_INTENT.lock().unwrap();
        let matches = intent
            .as_ref()
            .is_some_and(|value| value.pid == pid && value.at.elapsed() < Duration::from_secs(1));
        if matches {
            intent.take().map(|value| value.window_id)
        } else {
            *intent = None;
            None
        }
    };
    let raise_tail = if own_target.is_some() {
        HashSet::new()
    } else {
        window_ids.iter().copied().collect()
    };
    ACTIVATIONS.lock().unwrap().insert(
        pid,
        ActivationState {
            activated_at,
            until: Instant::now() + Duration::from_millis(500),
            focus_bumped: own_target.is_some(),
            raise_tail,
            own_target,
        },
    );
}

pub(crate) fn activation_token(pid: i32) -> Option<Instant> {
    ACTIVATIONS
        .lock()
        .unwrap()
        .get(&pid)
        .map(|state| state.activated_at)
}

/// Decide whether a WindowServer 808 should bump MRU; this is the main-thread state transition.
pub(crate) fn focus_should_bump(pid: i32, window_id: u32) -> bool {
    let now = Instant::now();
    {
        let mut intent = OWN_FOCUS_INTENT.lock().unwrap();
        if let Some(value) = *intent {
            if value.at.elapsed() >= Duration::from_secs(1) {
                *intent = None;
            } else if value.pid == pid && value.window_id == window_id {
                *intent = None;
                return false;
            }
        }
    }
    let mut activations = ACTIVATIONS.lock().unwrap();
    let Some(state) = activations.get_mut(&pid) else {
        return true;
    };
    if state.until <= now {
        activations.remove(&pid);
        return true;
    }
    if state.own_target == Some(window_id) {
        state.own_target = None;
        state.focus_bumped = true;
        return false;
    }
    if !state.focus_bumped {
        state.focus_bumped = true;
        return true;
    }
    if state.raise_tail.remove(&window_id) {
        return false;
    }
    true
}

/// The AX focused-window query is a backstop only until a real 808 arrives.
pub(crate) fn ax_focus_backstop_allowed(pid: i32) -> bool {
    let now = Instant::now();
    let mut activations = ACTIVATIONS.lock().unwrap();
    let Some(state) = activations.get_mut(&pid) else {
        return true;
    };
    if state.until <= now {
        activations.remove(&pid);
        return true;
    }
    if state.focus_bumped {
        false
    } else {
        state.focus_bumped = true;
        true
    }
}

/// Update WindowServer subscriptions and retain both PID -> many windows and CGWindowID -> PID
/// indexes.
pub(crate) fn update_subscriptions(subscriptions: &[(u32, i32)]) -> bool {
    let registry = registry_from_subscriptions(subscriptions);
    let mut ids: Vec<u32> = registry.by_window.keys().copied().collect();
    {
        let mut history = WINDOW_OWNER_HISTORY.lock().unwrap();
        history.retain(|_, (_, seen_at)| seen_at.elapsed() <= OWNER_HISTORY_TTL);
        for (&window_id, &pid) in &registry.by_window {
            history.insert(window_id, (pid, Instant::now()));
        }
    }
    *WINDOW_REGISTRY.lock().unwrap() = registry;

    let Some(connection) = *MAIN_CONNECTION else {
        return false;
    };
    let Some(request) = *REQUEST_NOTIFICATIONS else {
        return false;
    };
    ids.sort_unstable();
    let (window_ptr, window_count) = if ids.is_empty() {
        (std::ptr::null_mut(), 0)
    } else {
        (ids.as_mut_ptr(), ids.len() as i32)
    };
    let result = unsafe { request(connection, window_ptr, window_count) };
    if result != 0 {
        SPACE_MEMBERSHIP_TRACKING_AVAILABLE.store(false, Ordering::Release);
        if !SUBSCRIPTION_FAILURE_LOGGED.swap(true, Ordering::Relaxed) {
            log_info!(
                "WindowServer lifecycle subscription update failed: windows={} status={}",
                ids.len(),
                result
            );
        }
    } else {
        SPACE_MEMBERSHIP_TRACKING_AVAILABLE.store(
            SPACE_MEMBERSHIP_REGISTRATIONS_OK.load(Ordering::Acquire),
            Ordering::Release,
        );
        SUBSCRIPTION_FAILURE_LOGGED.store(false, Ordering::Relaxed);
    }
    result == 0
}

pub(crate) fn owner_for_window(window_id: u32) -> Option<i32> {
    WINDOW_REGISTRY
        .lock()
        .unwrap()
        .by_window
        .get(&window_id)
        .copied()
}

/// Resolve a window against the live subscription index, then the recent owner history. A window
/// that was subscribed and then dropped from a refresh can still emit a membership event, so the
/// history keeps it attributable instead of being reported as an unknown owner.
pub(crate) fn owner_for_window_with_history(window_id: u32) -> Option<i32> {
    if let Some(pid) = owner_for_window(window_id) {
        return Some(pid);
    }
    let mut history = WINDOW_OWNER_HISTORY.lock().unwrap();
    let (pid, seen_at) = history.get(&window_id).copied()?;
    if seen_at.elapsed() > OWNER_HISTORY_TTL {
        history.remove(&window_id);
        None
    } else {
        Some(pid)
    }
}

/// Resolve a destroyed window from the live subscription index or its short-lived history.
/// Destruction can arrive after a subscription refresh, so retain the recent owner briefly
/// instead of guessing a PID from a post-destruction CG lookup.
pub(crate) fn owner_for_destroyed_window(window_id: u32) -> Option<i32> {
    owner_for_window_with_history(window_id)
}

pub(crate) fn forget_destroyed_window_owner(window_id: u32) {
    WINDOW_OWNER_HISTORY.lock().unwrap().remove(&window_id);
}

pub(crate) fn window_ids_for_pid(pid: i32) -> Vec<u32> {
    let mut ids: Vec<u32> = WINDOW_REGISTRY
        .lock()
        .unwrap()
        .by_pid
        .get(&pid)
        .into_iter()
        .flat_map(|ids| ids.iter().copied())
        .collect();
    ids.sort_unstable();
    ids
}

pub(crate) fn space_membership_tracking_available() -> bool {
    SPACE_MEMBERSHIP_TRACKING_AVAILABLE.load(Ordering::Acquire)
}

pub(crate) fn take_space_evidence_discontinuity() -> bool {
    SPACE_EVIDENCE_DISCONTINUITY.swap(false, Ordering::AcqRel)
}

pub(crate) fn drain_main() -> Vec<WindowServerEvent> {
    let mut events = MAIN_EVENTS.lock().unwrap();
    let drained = events.drain(..).collect::<Vec<_>>();
    DELIVERY_SCHEDULED.store(false, Ordering::Release);
    if !events.is_empty() {
        drop(events);
        schedule_main_delivery();
    }
    drained
}

#[cfg(test)]
#[allow(clippy::items_after_test_module)]
mod tests {
    use super::*;

    #[test]
    fn space_membership_payload_reads_space_then_window_and_rejects_invalid_data() {
        let mut payload = Vec::new();
        payload.extend_from_slice(&0x1122_3344_5566_7788u64.to_ne_bytes());
        payload.extend_from_slice(&0x99AA_BBCCu32.to_ne_bytes());
        assert_eq!(
            decode_space_membership_payload(&payload),
            Some((0x1122_3344_5566_7788, 0x99AA_BBCC))
        );
        assert_eq!(decode_space_membership_payload(&payload[..11]), None);
        assert_eq!(decode_space_membership_payload(&[0; 12]), None);
    }

    #[test]
    fn registry_supports_many_windows_for_one_pid() {
        let registry = registry_from_subscriptions(&[(0x1001, 10), (0x1002, 10), (0x2001, 20)]);

        assert_eq!(registry.by_window.get(&0x1001), Some(&10));
        assert_eq!(registry.by_window.get(&0x1002), Some(&10));
        assert_eq!(registry.by_pid.get(&10).map(HashSet::len), Some(2));
        assert_eq!(registry.by_window.get(&0x9999), None);
    }

    #[test]
    fn repeated_focus_events_keep_their_reported_order() {
        MAIN_EVENTS.lock().unwrap().clear();
        enqueue_main_event(WindowServerEvent::Focused(11, Instant::now()));
        enqueue_main_event(WindowServerEvent::Focused(12, Instant::now()));
        enqueue_main_event(WindowServerEvent::Focused(11, Instant::now()));
        let order = MAIN_EVENTS
            .lock()
            .unwrap()
            .iter()
            .filter_map(|event| match event {
                WindowServerEvent::Focused(window, _) => Some(*window),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            order,
            vec![11, 12, 11],
            "B -> A -> B must keep both ownership transitions in order"
        );
        MAIN_EVENTS.lock().unwrap().clear();
    }

    #[test]
    fn external_activation_bumps_first_focus_and_ignores_raise_tail() {
        let pid = i32::MAX - 101;
        let first = 0x1001;
        let sibling = 0x1002;
        ACTIVATIONS.lock().unwrap().remove(&pid);
        OWN_FOCUS_INTENT.lock().unwrap().take();

        begin_activation(pid, &[first, sibling], Instant::now());
        assert!(focus_should_bump(pid, first));
        assert!(!focus_should_bump(pid, sibling));

        ACTIVATIONS.lock().unwrap().remove(&pid);
    }

    #[test]
    fn own_focus_is_not_counted_as_external_mru_bump() {
        let pid = i32::MAX - 102;
        let target = 0x2001;
        ACTIVATIONS.lock().unwrap().remove(&pid);
        OWN_FOCUS_INTENT.lock().unwrap().take();

        note_own_focus(pid, target);
        begin_activation(pid, &[target], Instant::now());
        assert!(!focus_should_bump(pid, target));

        ACTIVATIONS.lock().unwrap().remove(&pid);
        OWN_FOCUS_INTENT.lock().unwrap().take();
    }

    #[test]
    fn ax_backstop_consumes_the_first_focus_slot() {
        let pid = i32::MAX - 103;
        let focused = 0x3001;
        ACTIVATIONS.lock().unwrap().remove(&pid);
        OWN_FOCUS_INTENT.lock().unwrap().take();

        begin_activation(pid, &[focused], Instant::now());
        assert!(ax_focus_backstop_allowed(pid));
        assert!(!focus_should_bump(pid, focused));

        ACTIVATIONS.lock().unwrap().remove(&pid);
    }
}

fn schedule_main_delivery() {
    if DELIVERY_SCHEDULED.swap(true, Ordering::AcqRel) {
        return;
    }
    let Some(controller) = CONTROLLER.lock().unwrap().map(|ptr| ptr.0) else {
        DELIVERY_SCHEDULED.store(false, Ordering::Release);
        return;
    };
    unsafe {
        let _: () = msg_send![controller,
            performSelectorOnMainThread: sel!(handleWindowServerEvent:),
            withObject: std::ptr::null::<AnyObject>(),
            waitUntilDone: false
        ];
    }
}
