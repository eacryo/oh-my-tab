//! Exact per-window raising through the SLPS private APIs.

use super::hidden_apps;
use super::*;
use crate::ffi::RetainedCf;

// Private APIs (loaded via skylight.rs's shared dlopen/dlsym helpers).

#[repr(C)]
#[derive(Clone, Copy)]
struct ProcessSerialNumber {
    high_long_of_psn: u32,
    low_long_of_psn: u32,
}

type AxGetWindowFn = unsafe extern "C" fn(AXUIElementRef, *mut u32) -> AXError;
type GetProcessForPIDFn = unsafe extern "C" fn(i32, *mut ProcessSerialNumber) -> i32;
type SlpSetFrontFn = unsafe extern "C" fn(*mut ProcessSerialNumber, u32, i32) -> i32;
type SlpsPostEventRecordFn = unsafe extern "C" fn(*mut ProcessSerialNumber, *mut u8) -> i32;

static AX_GET_WINDOW: std::sync::LazyLock<Option<AxGetWindowFn>> =
    std::sync::LazyLock::new(|| unsafe {
        // _AXUIElementGetWindow is a private HIServices symbol: dlopen, then dlsym.
        skylight::load_private_symbol(skylight::HISERVICES_PATH, "_AXUIElementGetWindow")
    });
static GET_PROCESS_FOR_PID: std::sync::LazyLock<Option<GetProcessForPIDFn>> =
    std::sync::LazyLock::new(|| unsafe {
        // GetProcessForPID also lives in HIServices: dlopen, then dlsym.
        skylight::load_private_symbol(skylight::HISERVICES_PATH, "GetProcessForPID")
    });
static SLP_SET_FRONT: std::sync::LazyLock<Option<SlpSetFrontFn>> =
    std::sync::LazyLock::new(|| unsafe {
        // SkyLight is a private framework, so its symbols only resolve after dlopen.
        skylight::load_private_symbol(skylight::SKYLIGHT_PATH, "_SLPSSetFrontProcessWithOptions")
    });
static SLPS_POST_EVENT_RECORD: std::sync::LazyLock<Option<SlpsPostEventRecordFn>> =
    std::sync::LazyLock::new(|| unsafe {
        // Synthetic mouse events for make_key_window go through SkyLight's
        // SLPSPostEventRecordTo as well.
        skylight::load_private_symbol(skylight::SKYLIGHT_PATH, "SLPSPostEventRecordTo")
    });

/// Get a CGWindowID for an AX window (private API _AXUIElementGetWindow).
/// Used to pair AX windows with CG windows by CGWindowID instead of guessing
/// by order/title (apps like Edge with no CG window name used to mismatch,
/// corrupting mru/raise targeting). The thumbnail module's AXObserver callback
/// also uses it to resolve newly created windows' cgwids.
pub(crate) unsafe fn ax_window_cgwid(element: AXUIElementRef) -> Option<u32> {
    let f = (*AX_GET_WINDOW)?;
    let mut wid: u32 = 0;
    if f(element, &mut wid) == K_AX_SUCCESS && wid != 0 {
        Some(wid)
    } else {
        None
    }
}

/// Get the CGWindowID of an app's currently focused window (kAXFocusedWindow ->
/// _AXUIElementGetWindow). More reliable than AX[0]: the AX window array order
/// isn't always frontmost-first, but kAXFocusedWindow is the explicitly focused window.
pub(crate) unsafe fn focused_window_cgwid(pid: i32) -> Option<u32> {
    let app = AXUIElementCreateApplication(pid);
    if app.is_null() {
        return None;
    }
    AXUIElementSetMessagingTimeout(app, 0.05); // 50ms timeout so a hung app cannot block us.
    let focused_key = cf_string_new("AXFocusedWindow");
    let mut focused: *const c_void = std::ptr::null();
    let err = AXUIElementCopyAttributeValue(app, focused_key, &mut focused);
    CFRelease(focused_key);
    CFRelease(app);
    if err != K_AX_SUCCESS || focused.is_null() {
        return None;
    }
    let wid = ax_window_cgwid(focused);
    CFRelease(focused);
    wid
}

/// Raise only one window (by CGWindowID) at the WindowServer level via the
/// SkyLight private API _SLPSSetFrontProcessWithOptions -- does NOT raise all
/// of the app's windows the way activate(AllWindows) does.
///
/// The mode is 0x200 (kCPSUserGenerated, from yabai's kCPS* constants):
/// it marks this front-switch as user-initiated. macOS 14+ suppresses input-focus transfer
/// for non-user-initiated programmatic front-switches (the target window's traffic lights go
/// grey until a click); 0x200 is what bypasses that suppression. The old code passed 2, which
/// is not a valid flag -- one root cause of the grey traffic lights.
unsafe fn raise_window_slps(pid: i32, wid: u32) -> bool {
    let get_psn = match *GET_PROCESS_FOR_PID {
        Some(f) => f,
        None => {
            log_missing_slps_symbol(
                &SLPS_GET_PROCESS_MISSING_LOGGED,
                "[raise] SLPS unavailable: GetProcessForPID symbol missing",
            );
            return false;
        }
    };
    let set_front = match *SLP_SET_FRONT {
        Some(f) => f,
        None => {
            log_missing_slps_symbol(
                &SLPS_SET_FRONT_MISSING_LOGGED,
                "[raise] SLPS unavailable: _SLPSSetFrontProcessWithOptions symbol missing",
            );
            return false;
        }
    };
    let mut psn = ProcessSerialNumber {
        high_long_of_psn: 0,
        low_long_of_psn: 0,
    };
    let psn_status = get_psn(pid, &mut psn);
    if psn_status != 0 {
        log_debug!(
            "[raise] SLPS failed: GetProcessForPID pid={} status={}",
            pid,
            psn_status
        );
        return false;
    }
    let status = set_front(&mut psn, wid, 0x200); // kCPSUserGenerated; CGError success == 0
    if status != 0 {
        log_debug!(
            "[raise] SLPS failed: _SLPSSetFrontProcessWithOptions pid={} cgwid={} status={}",
            pid,
            wid,
            status
        );
    }
    status == 0
}

/// Make the window `wid` the key window of its app by posting a synthetic left-mouse-down
/// to the WindowServer via the SkyLight private API SLPSPostEventRecordTo.
/// macOS 14+ downgraded NSRunningApplication.activate to an advisory "request"; posting
/// this click is the only reliable way left to move key focus across apps. The 0x200
/// userGenerated front-switch only fronts the window -- the key state needs this click.
/// The click is aimed far beyond the window's bottom-right corner, so it hit-tests to no view
/// or resize edge (nothing is clicked). The event is delivered to the window by CGWindowID,
/// not by the click point.
/// The layout follows a reverse-engineering of CGSInternal/CGSEvent.h; the buffer must be
/// at least 0x100 bytes and zeroed, or CGSEncodeEventRecord reads past it on macOS 14.7.4+
/// and SIGABRTs (paneru issue 123).
unsafe fn make_key_window(pid: i32, wid: u32) -> bool {
    let get_psn = match *GET_PROCESS_FOR_PID {
        Some(f) => f,
        None => {
            log_missing_slps_symbol(
                &SLPS_GET_PROCESS_MISSING_LOGGED,
                "[raise] key click unavailable: GetProcessForPID symbol missing",
            );
            return false;
        }
    };
    let post = match *SLPS_POST_EVENT_RECORD {
        Some(f) => f,
        None => {
            log_missing_slps_symbol(
                &SLPS_POST_EVENT_MISSING_LOGGED,
                "[raise] key click unavailable: SLPSPostEventRecordTo symbol missing",
            );
            return false;
        }
    };
    let mut psn = ProcessSerialNumber {
        high_long_of_psn: 0,
        low_long_of_psn: 0,
    };
    let psn_status = get_psn(pid, &mut psn);
    if psn_status != 0 {
        log_debug!(
            "[raise] key click failed: GetProcessForPID pid={} status={}",
            pid,
            psn_status
        );
        return false;
    }
    // Zeroed 0x100-byte buffer: the record declares 0xf8 (offset 0x04); the extra space
    // prevents the out-of-bounds read crash.
    let mut bytes = vec![0u8; 0x100];
    bytes[0x04] = 0xf8; // record length
    bytes[0x3a] = 0x10; // undocumented flag (as yabai/Hammerspoon)
                        // target CGWindowID @ 0x3c (4 bytes, LE)
    bytes[0x3c..0x40].copy_from_slice(&wid.to_le_bytes());
    // Window-relative click point at 0x20 (16 bytes = a CGPoint of two f64), far away from the content
    // and the resize areas.
    bytes[0x20..0x28].copy_from_slice(&(300_000.0f64).to_le_bytes());
    bytes[0x28..0x30].copy_from_slice(&(300_000.0f64).to_le_bytes());
    // 0x08 = CGSEventType: one left-mouse-down makes the target window key.
    bytes[0x08] = 0x01;
    let status = post(&mut psn, bytes.as_mut_ptr());
    if status != 0 {
        log_debug!(
            "[raise] key click failed: SLPSPostEventRecordTo pid={} cgwid={} status={}",
            pid,
            wid,
            status
        );
    }
    status == 0
}

/// Whether the target app and our own NSApplication both offer the cooperative activation pair
/// (`yieldActivationToApplication:` + `activateFromApplication:options:`, macOS 14+).
pub(crate) fn cooperative_activation_available(app: *mut AnyObject) -> bool {
    unsafe {
        if app.is_null() {
            return false;
        }
        let target_responds: bool =
            msg_send![app, respondsToSelector: sel!(activateFromApplication:options:)];
        if !target_responds {
            return false;
        }
        let nsapp: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        if nsapp.is_null() {
            return false;
        }
        msg_send![nsapp, respondsToSelector: sel!(yieldActivationToApplication:)]
    }
}

/// Activate a cross-desktop target with the API the development switch asked for, reporting which
/// API was actually used (an explicitly requested cooperative call falls back on systems without it).
///
/// Main thread only (see [`activate_pid_cooperatively`]). The choice itself is
/// `raise_diagnostics::select_activation_api`, so the tests cover the decision this path makes.
pub(crate) fn activate_pid_with_api(
    pid: i32,
    request: super::raise_diagnostics::ActivationApiRequest,
) -> (bool, super::raise_diagnostics::ActivationApi) {
    use super::raise_diagnostics::{select_activation_api, ActivationApi};

    unsafe {
        let app: *mut AnyObject =
            msg_send![class!(NSRunningApplication), runningApplicationWithProcessIdentifier: pid];
        if app.is_null() {
            log_debug!("[raise] activation: no running app for pid={}", pid);
            return (false, ActivationApi::WithOptions);
        }
        let api = select_activation_api(request, cooperative_activation_available(app));
        let activated = match api {
            ActivationApi::FromApplication => activate_pid_cooperatively(pid),
            ActivationApi::WithOptions => activate_pid(pid),
        };
        (activated, api)
    }
}

/// Activate a cross-desktop target through the documented cooperative handover (macOS 14+): yield
/// our own activation to it, then let it take the active status from us.
///
/// Main thread only, and deliberately a separate entry point from `activate_pid` (which the
/// background restore path also calls): both `yieldActivationToApplication:` and
/// `activateFromApplication:options:` are AppKit calls, and the header states the source
/// application should yield *before* the activation request is sent. The API takes an
/// `NSRunningApplication` (the requester) -- passing an `NSApplication` there would be a type error
/// the compiler cannot see through `msg_send!`.
pub(crate) fn activate_pid_cooperatively(pid: i32) -> bool {
    unsafe {
        let app: *mut AnyObject =
            msg_send![class!(NSRunningApplication), runningApplicationWithProcessIdentifier: pid];
        if app.is_null() {
            log_debug!(
                "[raise] cooperative activation: no running app for pid={}",
                pid
            );
            return false;
        }
        if !cooperative_activation_available(app) {
            return false;
        }
        let source: *mut AnyObject = msg_send![class!(NSRunningApplication), currentApplication];
        let nsapp: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
        let _: () = msg_send![nsapp, yieldActivationToApplication: app];
        let activated: bool = msg_send![app, activateFromApplication: source, options: 0usize];
        if !activated {
            log_debug!(
                "[raise] cooperative activation refused: pid={} activateFromApplication=false",
                pid
            );
        }
        activated
    }
}

/// Ask AppKit to activate an application without raising all of its windows.
/// This is used only after the precise WindowServer path reports a transient failure.
pub(crate) fn activate_pid(pid: i32) -> bool {
    unsafe {
        let app: *mut AnyObject =
            msg_send![class!(NSRunningApplication), runningApplicationWithProcessIdentifier: pid];
        if app.is_null() {
            log_debug!("[raise] activate fallback: no running app for pid={}", pid);
            return false;
        }
        let activated: bool = msg_send![app, activateWithOptions: 0usize];
        if !activated {
            log_debug!(
                "[raise] activate fallback failed: pid={} activateWithOptions=false",
                pid
            );
        }
        activated
    }
}

/// Build a CFString from &str (+1 reference; caller CFReleases). Reused by window control.
pub(crate) fn cf_string_new(s: &str) -> *const c_void {
    let c_str = std::ffi::CString::new(s).unwrap();
    unsafe { CFStringCreateWithCString(std::ptr::null(), c_str.as_ptr(), 0x08000100) }
}

/// The closed set of CG/WindowServer dictionary keys this crate reads.
///
/// A closed enum rather than a `&str` parameter: every caller passes one of these literals, and
/// naming them once is what lets each key's CFString be created a single time. There is no table
/// with a capacity to overflow and no per-call allocation -- the two failure modes a string-keyed
/// cache had.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum CgKey {
    Layer,
    OwnerPid,
    Number,
    Bounds,
    Alpha,
    IsOnscreen,
    OwnerName,
    Name,
    X,
    Y,
    Width,
    Height,
}

impl CgKey {
    fn literal(self) -> &'static str {
        match self {
            CgKey::Layer => "kCGWindowLayer",
            CgKey::OwnerPid => "kCGWindowOwnerPID",
            CgKey::Number => "kCGWindowNumber",
            CgKey::Bounds => "kCGWindowBounds",
            CgKey::Alpha => "kCGWindowAlpha",
            CgKey::IsOnscreen => "kCGWindowIsOnscreen",
            CgKey::OwnerName => "kCGWindowOwnerName",
            CgKey::Name => "kCGWindowName",
            CgKey::X => "X",
            CgKey::Y => "Y",
            CgKey::Width => "Width",
            CgKey::Height => "Height",
        }
    }

    fn index(self) -> usize {
        self as usize
    }

    /// The key's CFString, created once and held for the lifetime of the process.
    ///
    /// `RetainedCf` owns the +1 and would release it on drop, but a `LazyLock` static is not
    /// dropped at exit, so the process's own teardown reclaims it. That is deliberate: promising
    /// an orderly release for a static the program cannot order is the same mistake as caching a
    /// raw pointer behind an integer.
    ///
    /// `None` means the CFString could not be created (allocation failure); the caller then takes
    /// the temporary path in `with`, so a failed static never becomes a null key passed to CF.
    fn cf_static(self) -> Option<*const c_void> {
        static KEYS: std::sync::LazyLock<[Option<RetainedCf<c_void>>; 12]> =
            std::sync::LazyLock::new(|| {
                [
                    CgKey::Layer,
                    CgKey::OwnerPid,
                    CgKey::Number,
                    CgKey::Bounds,
                    CgKey::Alpha,
                    CgKey::IsOnscreen,
                    CgKey::OwnerName,
                    CgKey::Name,
                    CgKey::X,
                    CgKey::Y,
                    CgKey::Width,
                    CgKey::Height,
                ]
                .map(|key| {
                    let created = cf_string_new(key.literal());
                    // A null pointer must never be wrapped: RetainedCf would then be a "held"
                    // object holding nothing, and CFDictionaryGetValue would receive null.
                    (!created.is_null()).then(|| unsafe { RetainedCf::from_retained(created) })
                })
            });
        KEYS[self.index()].as_ref().map(|held| held.ptr)
    }

    /// Run `f` with this key's CFString.
    ///
    /// The static key is borrowed, never released here. When the static could not be created, a
    /// temporary is made and released again -- the pre-existing per-call behaviour, which cannot
    /// leak. `None` (and no call to `f`) is reserved for "no usable key at all".
    fn with<R>(self, f: impl FnOnce(*const c_void) -> R) -> Option<R> {
        if let Some(held) = self.cf_static() {
            return Some(f(held));
        }
        let temporary = cf_string_new(self.literal());
        if temporary.is_null() {
            log_info!("[collect] CFString for a window key could not be created");
            return None;
        }
        let out = f(temporary);
        unsafe { CFRelease(temporary) };
        Some(out)
    }
}
pub(super) unsafe fn cache_ax_window_element(
    pid: i32,
    process_start_time_us: Option<u64>,
    cgwid: u32,
    element: AXUIElementRef,
) {
    let Some(process_start_time_us) = process_start_time_us else {
        return;
    };
    if cgwid == 0 || element.is_null() {
        return;
    }
    let key = AxWindowCacheKey {
        pid,
        process_start_time_us,
        cgwid,
    };
    CFRetain(element);
    let old = AX_WINDOW_CACHE
        .lock()
        .unwrap()
        .insert(key, CachedAxElement(element));
    if let Some(old) = old {
        CFRelease(old.0);
    }
}

pub(super) unsafe fn cached_ax_window_element(
    pid: i32,
    process_start_time_us: Option<u64>,
    cgwid: u32,
) -> Option<AXUIElementRef> {
    let key = AxWindowCacheKey {
        pid,
        process_start_time_us: process_start_time_us?,
        cgwid,
    };
    let cache = AX_WINDOW_CACHE.lock().unwrap();
    let cached = cache.get(&key).copied()?;
    // Retain while the cache lock is still held: replacing or clearing the entry releases the old
    // element, so copying the bare pointer first and retaining after the temporary lock would race.
    // The caller owns this temporary retain and must CFRelease it after the AX operations.
    CFRetain(cached.0);
    drop(cache);
    Some(cached.0)
}

pub(super) unsafe fn invalidate_cached_ax_window_element(
    pid: i32,
    process_start_time_us: Option<u64>,
    cgwid: u32,
    element: AXUIElementRef,
) {
    let Some(process_start_time_us) = process_start_time_us else {
        return;
    };
    let key = AxWindowCacheKey {
        pid,
        process_start_time_us,
        cgwid,
    };
    let removed = {
        let mut cache = AX_WINDOW_CACHE.lock().unwrap();
        if cache.get(&key).is_some_and(|cached| cached.0 == element) {
            cache.remove(&key)
        } else {
            None
        }
    };
    if let Some(removed) = removed {
        CFRelease(removed.0);
    }
}

/// Whether `key` belongs to the given process (any incarnation, any window).
fn ax_window_cache_key_in_pid(key: &AxWindowCacheKey, pid: i32) -> bool {
    key.pid == pid
}

/// Whether `key` is the given window of the given process.
///
/// Matches on pid AND cgwid: pid alone would take out the live app's other windows, and dropping
/// cgwid would take out none of this window's incarnations -- which is the residue the
/// per-window sweep exists to clear. `process_start_time_us` is deliberately not compared: after a
/// pid is recycled, an entry from the dead incarnation carries the same (pid, cgwid) and is
/// equally stale.
fn ax_window_cache_key_in_window(key: &AxWindowCacheKey, pid: i32, cgwid: u32) -> bool {
    key.pid == pid && key.cgwid == cgwid
}

/// Select the cache keys a targeted sweep should drop.
///
/// Pure so the per-process and per-window sweeps share one tested selection step, and so the
/// predicates are unit-testable without live `AXUIElement` refs (which `CFRetain` would require).
fn ax_window_cache_keys_to_drop(
    keys: &[AxWindowCacheKey],
    matches: impl Fn(&AxWindowCacheKey) -> bool,
) -> Vec<AxWindowCacheKey> {
    keys.iter().filter(|key| matches(key)).copied().collect()
}

/// Remove the given keys from the cache and release their retained elements.
fn drop_ax_window_cache_keys(keys: Vec<AxWindowCacheKey>) {
    let removed: Vec<_> = keys
        .into_iter()
        .filter_map(|key| AX_WINDOW_CACHE.lock().unwrap().remove(&key))
        .collect();
    for element in removed {
        unsafe { CFRelease(element.0) };
    }
}

pub(crate) fn clear_ax_window_cache_for_pid(pid: i32) {
    // Same reason as the per-window sweep: a recycled pid must not inherit another-desktop evidence,
    // nor the AX-identity history of the process that just ended.
    crate::thumbnail::forget_process_scope(pid);
    // Resolve the incarnation from the cache captured while the process was alive: after termination
    // `resolve_app_identity` can answer for a recycled pid, which would veto the new incarnation and
    // leave the ended one unvetoed.
    forget_ax_identified_process(pid, cached_process_start_time(pid));
    let keys = {
        let cache = AX_WINDOW_CACHE.lock().unwrap();
        let snapshot: Vec<_> = cache.keys().copied().collect();
        ax_window_cache_keys_to_drop(&snapshot, |key| ax_window_cache_key_in_pid(key, pid))
    };
    drop_ax_window_cache_keys(keys);
    AX_SNAPSHOT_CACHE.lock().unwrap().remove(&pid);
}

/// Drop the cached AXUIElement for one destroyed window.
///
/// The cache key carries `cgwid`, so the map accumulates one retained element per window rather
/// than per process: an app that keeps opening and closing windows (a browser, a terminal with
/// short-lived windows) grows it while staying alive, and `clear_ax_window_cache_for_pid` never
/// sees those entries. WindowServer's `Destroyed` event is the reliable signal that a window is
/// gone -- unlike process termination, whose NSWorkspace notification can be missed entirely --
/// so the destroy path calls this alongside `forget_destroyed_window`.
pub(crate) fn clear_ax_window_cache_for_window(pid: i32, cgwid: u32) {
    // The window is gone, so its other-desktop evidence must go with it: a recycled CGWindowID must
    // not inherit "this is on another desktop" and lose its thumbnail eligibility.
    crate::thumbnail::forget_window_scope(pid, cgwid);
    let keys = {
        let cache = AX_WINDOW_CACHE.lock().unwrap();
        let snapshot: Vec<_> = cache.keys().copied().collect();
        ax_window_cache_keys_to_drop(&snapshot, |key| {
            ax_window_cache_key_in_window(key, pid, cgwid)
        })
    };
    drop_ax_window_cache_keys(keys);
}

/// The process incarnation last cached for this pid (the AX snapshot cache is written by every
/// collection while the process is alive). `None` when nothing was ever cached for it.
fn cached_process_start_time(pid: i32) -> Option<u64> {
    AX_SNAPSHOT_CACHE
        .lock()
        .unwrap()
        .get(&pid)
        .and_then(|snapshot| snapshot.process_start_time_us)
}

pub(super) fn cached_ax_snapshot(
    pid: i32,
    process_start_time_us: Option<u64>,
) -> Option<Vec<AxWindowInfo>> {
    let start = process_start_time_us?;
    let cache = AX_SNAPSHOT_CACHE.lock().unwrap();
    let snapshot = cache.get(&pid)?;
    if snapshot.process_start_time_us != Some(start)
        || snapshot.refreshed_at.elapsed() > AX_SNAPSHOT_CACHE_TTL
    {
        return None;
    }
    Some(snapshot.windows.clone())
}

pub(super) fn cache_ax_snapshot(
    pid: i32,
    process_start_time_us: Option<u64>,
    windows: &[AxWindowInfo],
) {
    if process_start_time_us.is_none() {
        return;
    }
    AX_SNAPSHOT_CACHE.lock().unwrap().insert(
        pid,
        CachedAxSnapshot {
            process_start_time_us,
            refreshed_at: Instant::now(),
            windows: windows.to_vec(),
        },
    );
}

pub(super) fn cf_dict_get_string(dict: *const c_void, key: CgKey) -> Option<String> {
    let value = key.with(|cf_key| unsafe { CFDictionaryGetValue(dict, cf_key) })?;
    if value.is_null() {
        return None;
    }
    cf_to_rust_string(value)
}

pub(super) fn cf_dict_get_i32(dict: *const c_void, key: CgKey) -> Option<i32> {
    let value = key.with(|cf_key| unsafe { CFDictionaryGetValue(dict, cf_key) })?;
    if value.is_null() {
        return None;
    }
    let mut num: i32 = 0;
    let ok = unsafe { CFNumberGetValue(value, 3, &mut num as *mut i32 as *mut c_void) };
    if ok {
        Some(num)
    } else {
        None
    }
}

pub(super) fn cf_dict_get_u32(dict: *const c_void, key: CgKey) -> Option<u32> {
    let value = key.with(|cf_key| unsafe { CFDictionaryGetValue(dict, cf_key) })?;
    if value.is_null() {
        return None;
    }
    let mut num: i32 = 0;
    let ok = unsafe { CFNumberGetValue(value, 3, &mut num as *mut i32 as *mut c_void) };
    if ok {
        Some(num as u32)
    } else {
        None
    }
}

/// Read a CFNumber double from a CG dict (e.g. kCGWindowAlpha). CFNumberGetValue type 13 =
/// kCFNumberDoubleType.
pub(super) fn cf_dict_get_f64(dict: *const c_void, key: CgKey) -> Option<f64> {
    let value = key.with(|cf_key| unsafe { CFDictionaryGetValue(dict, cf_key) })?;
    if value.is_null() {
        return None;
    }
    let mut num: f64 = 0.0;
    let ok = unsafe { CFNumberGetValue(value, 13, &mut num as *mut f64 as *mut c_void) };
    if ok {
        Some(num)
    } else {
        None
    }
}

// Read a CFBoolean from a CG dict (e.g. kCGWindowIsOnscreen).
pub(super) fn cf_dict_get_bool(dict: *const c_void, key: CgKey) -> Option<bool> {
    let value = key.with(|cf_key| unsafe { CFDictionaryGetValue(dict, cf_key) })?;
    if value.is_null() {
        return None;
    }
    Some(unsafe { CFBooleanGetValue(value) })
}

/// Read kCGWindowBounds (a nested dict: X/Y/Width/Height) from a CG dict, returning (x, y, w, h).
/// Used to determine the active window's screen (the overlay's "follow active window" placement).
pub(super) fn cf_dict_get_bounds(dict: *const c_void, key: CgKey) -> Option<(f64, f64, f64, f64)> {
    let value = key.with(|cf_key| unsafe { CFDictionaryGetValue(dict, cf_key) })?;
    if value.is_null() {
        return None;
    }
    let x = cf_dict_get_f64(value, CgKey::X)?;
    let y = cf_dict_get_f64(value, CgKey::Y)?;
    let w = cf_dict_get_f64(value, CgKey::Width)?;
    let h = cf_dict_get_f64(value, CgKey::Height)?;
    Some((x, y, w, h))
}
// AppIdentity / resolve_app_identity now live in crate::app_identity (breaking the
// module cycle with icon_cache); this module imports them above.

fn window_instance_key(
    pid: i32,
    process_start_time_us: Option<u64>,
    cgwid: u32,
) -> Option<WindowInstanceKey> {
    (pid > 0 && cgwid != 0).then_some(WindowInstanceKey {
        pid,
        process_start_time_us: process_start_time_us?,
        cgwid,
    })
}

pub(super) fn remember_non_normal_window(pid: i32, process_start_time_us: Option<u64>, cgwid: u32) {
    let Some(key) = window_instance_key(pid, process_start_time_us, cgwid) else {
        return;
    };
    let mut known = KNOWN_NON_NORMAL_WINDOWS.lock().unwrap();
    // A newly observed process incarnation with the same PID supersedes any stale entries from
    // the old incarnation. This also bounds the cache when a WindowServer destroy notification
    // is delayed or lost.
    known.retain(|entry| {
        entry.pid != key.pid || entry.process_start_time_us == key.process_start_time_us
    });
    known.insert(key);
}

pub(super) fn is_known_non_normal_window(
    pid: i32,
    process_start_time_us: Option<u64>,
    cgwid: u32,
) -> bool {
    window_instance_key(pid, process_start_time_us, cgwid)
        .is_some_and(|key| KNOWN_NON_NORMAL_WINDOWS.lock().unwrap().contains(&key))
}

/// Forget a destroyed window's sticky layer classification. CGWindowID is globally unique while
/// alive, so removing all entries with this ID is safe and prevents stale state on ID reuse.
pub(crate) fn forget_non_normal_window(cgwid: u32) {
    if cgwid == 0 {
        return;
    }
    KNOWN_NON_NORMAL_WINDOWS
        .lock()
        .unwrap()
        .retain(|entry| entry.cgwid != cgwid);
}

/// Close a window via AX (equivalent to clicking its close button): scan the pid's
/// AXWindows for cgwid; the PRIMARY path grabs the window's AXCloseButton and presses it;
/// the fallback is the window-level AXClose action (most apps no longer expose it on
/// macOS 26, hence the button-first approach). Works for minimized windows too. Returns
/// whether the close was initiated.
pub(crate) fn close_ax_window(pid: i32, cgwid: u32) -> bool {
    unsafe {
        let app = AXUIElementCreateApplication(pid);
        if app.is_null() {
            return false;
        }
        AXUIElementSetMessagingTimeout(app, 0.5);
        let windows_key = cf_string_new("AXWindows");
        let mut windows_array: *const c_void = std::ptr::null();
        let err = AXUIElementCopyAttributeValue(app, windows_key, &mut windows_array);
        CFRelease(windows_key);
        CFRelease(app);
        if err != K_AX_SUCCESS || windows_array.is_null() {
            return false;
        }
        let count = CFArrayGetCount(windows_array);
        let close_btn_key = cf_string_new("AXCloseButton");
        let press_key = cf_string_new("AXPress");
        let close_key = cf_string_new("AXClose");
        let mut ok = false;
        for i in 0..count {
            let element = CFArrayGetValueAtIndex(windows_array, i);
            if element.is_null() {
                continue;
            }
            if ax_window_cgwid(element) != Some(cgwid) {
                continue;
            }
            // Primary: the close button + AXPress (works on any standard window; verified
            // on System Settings and Chrome).
            let mut close_btn: *const c_void = std::ptr::null();
            if AXUIElementCopyAttributeValue(element, close_btn_key, &mut close_btn) == K_AX_SUCCESS
                && !close_btn.is_null()
            {
                ok = AXUIElementPerformAction(close_btn, press_key) == K_AX_SUCCESS;
                CFRelease(close_btn);
                break;
            }
            // Fallback: the window-level AXClose action.
            ok = AXUIElementPerformAction(element, close_key) == K_AX_SUCCESS;
            break;
        }
        CFRelease(close_btn_key);
        CFRelease(press_key);
        CFRelease(close_key);
        CFRelease(windows_array);
        ok
    }
}

/// Set a window's minimized state via AX, the same mutation the arrow-key window management
/// performs. Targets one exact window by its CGWindowID, unlike the frontmost-window entry in
/// `window_management` -- the switcher acts on the HIGHLIGHTED card. Returns whether AX accepted
/// the write; the caller must not treat that as "the window is now minimized", since the state is
/// observable only through a later scan.
pub(crate) fn set_ax_minimized(pid: i32, cgwid: u32, minimized: bool) -> bool {
    set_ax_minimized_scanned(pid, cgwid, minimized, &|| true)
}

fn set_ax_minimized_scanned(
    pid: i32,
    cgwid: u32,
    minimized: bool,
    should_write: &dyn Fn() -> bool,
) -> bool {
    if !should_write() {
        return false;
    }
    unsafe {
        let app = super::space_membership::OwnedCf(AXUIElementCreateApplication(pid));
        if app.0.is_null() {
            return false;
        }
        AXUIElementSetMessagingTimeout(app.0 as AXUIElementRef, 0.5);
        let windows_key = super::space_membership::OwnedCf(cf_string_new("AXWindows"));
        let mut raw_windows_array: *const c_void = std::ptr::null();
        let err = AXUIElementCopyAttributeValue(
            app.0 as AXUIElementRef,
            windows_key.0,
            &mut raw_windows_array,
        );
        if err != K_AX_SUCCESS || raw_windows_array.is_null() {
            if !raw_windows_array.is_null() {
                CFRelease(raw_windows_array);
            }
            return false;
        }
        let windows_array = super::space_membership::OwnedCf(raw_windows_array);
        let minimized_key = super::space_membership::OwnedCf(cf_string_new("AXMinimized"));
        let mut ok = false;
        let count = CFArrayGetCount(windows_array.0);
        for i in 0..count {
            let element = CFArrayGetValueAtIndex(windows_array.0, i);
            if element.is_null() || ax_window_cgwid(element) != Some(cgwid) {
                continue;
            }
            if !should_write() {
                break;
            }
            let target = if minimized {
                kCFBooleanTrue
            } else {
                kCFBooleanFalse
            };
            ok = AXUIElementSetAttributeValue(element, minimized_key.0, target) == K_AX_SUCCESS;
            break;
        }
        ok
    }
}

/// The three facts that may authorize an identity-verified write. Splitting them keeps the
/// cancellation-after-identity rule visible in a pure test instead of hiding it inside a closure.
fn identity_action_allowed(
    continue_before_identity: bool,
    identity_matches: bool,
    continue_after_identity: bool,
) -> bool {
    continue_before_identity && identity_matches && continue_after_identity
}

/// Set one window's minimized state with the process incarnation the caller already verified.
///
/// The Dock click worker has just enumerated the app's full AX window set, including windows the
/// Space-filtered `AXWindows` list does not publish. That enumeration caches the exact element; using
/// it here is what lets restore reach a minimized window on another Space. A stale cache write falls
/// back to the ordinary re-enumeration rather than being treated as proof either way.
pub(crate) fn set_ax_minimized_with_identity(
    pid: i32,
    identity_key: &str,
    process_start_time_us: Option<u64>,
    cgwid: u32,
    minimized: bool,
    should_continue: &dyn Fn() -> bool,
) -> bool {
    let verified = || {
        // Identity resolution can read executable metadata and block longer than the click that
        // authorized the write. Cancellation is therefore part of both ends of the identity check:
        // a stop or newer click that lands while metadata is being read still prevents the write.
        let continue_before_identity = should_continue();
        let identity_matches = continue_before_identity
            && crate::app_identity::is_same_instance(pid, identity_key, process_start_time_us);
        identity_action_allowed(
            continue_before_identity,
            identity_matches,
            should_continue(),
        )
    };
    if !verified() {
        return false;
    }
    unsafe {
        if let Some(element) = cached_ax_window_element(pid, process_start_time_us, cgwid) {
            let element = super::space_membership::OwnedCf(element);
            if !verified() {
                return false;
            }
            AXUIElementSetMessagingTimeout(element.0 as AXUIElementRef, 0.5);
            let minimized_key = super::space_membership::OwnedCf(cf_string_new("AXMinimized"));
            let target = if minimized {
                kCFBooleanTrue
            } else {
                kCFBooleanFalse
            };
            let ok = verified()
                && !minimized_key.0.is_null()
                && AXUIElementSetAttributeValue(
                    element.0 as AXUIElementRef,
                    minimized_key.0,
                    target,
                ) == K_AX_SUCCESS;
            if ok {
                return true;
            }
        }
    }
    set_ax_minimized_scanned(pid, cgwid, minimized, &verified)
}

/// Hide a running application (`NSRunningApplication hide`), the same call `command+H` makes.
/// Returns whether the request was accepted; a later lifecycle notification reports the truth.
/// Finder is deliberately excluded: macOS keeps a desktop owner, so hiding it makes the system
/// re-promote it and the window reappears -- which read as a broken toggle.
pub(crate) fn hide_application(pid: i32) -> bool {
    unsafe {
        let app: *mut AnyObject = msg_send![
            class!(NSRunningApplication),
            runningApplicationWithProcessIdentifier: pid
        ];
        if app.is_null() {
            return false;
        }
        // "Hide" always hides. An already-hidden app stays hidden: the switch promises "hide the
        // app", and un-hiding here would make the same key do the opposite of its label.
        msg_send![app, hide]
    }
}

/// Ask an application to quit (`NSRunningApplication terminate`). A successful call means only
/// that the request was DELIVERED: a save-confirmation sheet, a cancelled quit, or a hung event
/// loop all leave the process running. Callers must therefore never remove the app's cards on this
/// return value -- the ordinary lifecycle notifications and refresh report what actually happened.
pub(crate) fn terminate_application(pid: i32) -> bool {
    unsafe {
        let app: *mut AnyObject = msg_send![
            class!(NSRunningApplication),
            runningApplicationWithProcessIdentifier: pid
        ];
        if app.is_null() {
            return false;
        }
        msg_send![app, terminate]
    }
}

/// Ask a verified instance to quit.
///
/// The `NSRunningApplication` object this resolves is the one the request goes to; the instance is
/// checked between resolving it and sending, so a caller cannot verify one process and terminate
/// another by re-resolving the PID. `terminate` is still a REQUEST: a save sheet, a cancelled quit or
/// a hung event loop leave the app running, and callers must not derive state from the return value.
pub(crate) fn terminate_application_verified(
    pid: i32,
    identity_key: &str,
    process_start_time_us: Option<u64>,
    should_continue: &dyn Fn() -> bool,
) -> bool {
    if !should_continue() {
        return false;
    }
    // The worker that runs this is not a run-loop thread: every autoreleased object this function
    // makes (the application handle, the identity's strings) drains here, not at thread exit.
    objc2::rc::autoreleasepool(|_| unsafe {
        // Resolve ONCE, verify THAT object, and send to the same object: resolving a second time
        // would leave a window in which the PID names another process.
        let app: *mut AnyObject = msg_send![
            class!(NSRunningApplication),
            runningApplicationWithProcessIdentifier: pid
        ];
        if app.is_null() {
            return false;
        }
        let identity = crate::app_identity::identity_of_app(app, pid);
        if identity.key != identity_key
            || identity.process_start_time_us != process_start_time_us
            || process_start_time_us.is_none()
            || !should_continue()
        {
            return false;
        }
        if !should_continue() {
            return false;
        }
        msg_send![app, terminate]
    })
}

/// Force-quit a verified application instance (`NSRunningApplication forceTerminate`).
///
/// This is reserved for the user's explicit Option+Command+right-click gesture. The same one-object
/// verification rule as `terminate_application_verified` applies: a PID is never enough identity for
/// a destructive request.
pub(crate) fn force_terminate_application_verified(
    pid: i32,
    identity_key: &str,
    process_start_time_us: Option<u64>,
    should_continue: &dyn Fn() -> bool,
) -> bool {
    if !should_continue() {
        return false;
    }
    objc2::rc::autoreleasepool(|_| unsafe {
        let app: *mut AnyObject = msg_send![
            class!(NSRunningApplication),
            runningApplicationWithProcessIdentifier: pid
        ];
        if app.is_null() {
            return false;
        }
        let identity = crate::app_identity::identity_of_app(app, pid);
        if identity.key != identity_key
            || identity.process_start_time_us != process_start_time_us
            || process_start_time_us.is_none()
            || !should_continue()
        {
            return false;
        }
        if !should_continue() {
            return false;
        }
        msg_send![app, forceTerminate]
    })
}

/// Hide a verified application instance (`NSRunningApplication hide`, the ⌘H semantic).
///
/// The application object is resolved once, verified, and sent `hide` as that same object: resolving
/// again would reopen the PID-reuse window. Finder is refused by the callers rather than special-cased
/// here because the Dock toggle documents that exclusion as a user-visible rule.
pub(crate) fn hide_application_verified(
    pid: i32,
    identity_key: &str,
    process_start_time_us: Option<u64>,
    should_continue: &dyn Fn() -> bool,
) -> bool {
    if !should_continue() {
        return false;
    }
    objc2::rc::autoreleasepool(|_| unsafe {
        let app: *mut AnyObject = msg_send![
            class!(NSRunningApplication),
            runningApplicationWithProcessIdentifier: pid
        ];
        if app.is_null() {
            return false;
        }
        let identity = crate::app_identity::identity_of_app(app, pid);
        if identity.key != identity_key
            || identity.process_start_time_us != process_start_time_us
            || process_start_time_us.is_none()
            || !should_continue()
        {
            crate::log_debug!(
                "[raise] verified hide identity mismatch: pid={} key_expected={} key_current={} start_expected={:?} start_current={:?}",
                pid,
                identity_key,
                identity.key,
                process_start_time_us,
                identity.process_start_time_us
            );
            return false;
        }
        if !should_continue() {
            return false;
        }
        let requested_at = Instant::now();
        // The original confirmation window was 6 × 50ms. Keep the TOTAL unchanged: five cache
        // polls leave the rest for one bounded main-thread sample when a notification is missing.
        let confirmation_deadline = requested_at + std::time::Duration::from_millis(300);
        let accepted: bool = msg_send![app, hide];
        if accepted {
            return true;
        }
        // macOS can report false even when the hide request is delivered and acted on (observed
        // with Calculator on macOS 26). The caller is already on a worker after the native Dock
        // activation turn, so spend a short bounded wait confirming the state rather than reporting
        // a successful hide as a refusal. `isHidden` itself must stay on the main thread (it is a
        // dynamic AppKit property); the hide notification updates this cache, and the poll only
        // reads Rust state.
        for _ in 0..5 {
            let remaining = confirmation_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            std::thread::sleep(remaining.min(std::time::Duration::from_millis(50)));
            if !should_continue() {
                return false;
            }
            if hidden_apps::is_hidden_since(pid, process_start_time_us, requested_at) == Some(true)
            {
                return true;
            }
        }
        if !should_continue() {
            return false;
        }
        // A hidden state that did not change (the app was already hidden) produces no notification,
        // and a delivered hide whose notice was missed has no post-request cache write either. One
        // bounded main-thread sample closes both without falling back to a worker-side AppKit read.
        let remaining = confirmation_deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return false;
        }
        let hidden =
            hidden_apps::current_within(pid, process_start_time_us, remaining) == Some(true);
        hidden && should_continue()
    })
}

/// First half of the raise: WindowServer-level raise (SLPS) plus the synthetic click that
/// establishes the key window. Normal windows call it at commit time; minimized windows call it
/// from the background raiser after being restored.
pub(crate) fn raise_window_fast(pid: i32, cgwid: u32) -> (bool, bool) {
    if cgwid == 0 {
        return (false, false);
    }
    unsafe {
        //    Raise only this one window at the WindowServer level (SkyLight private API,
        //    mode=0x200 userGenerated), avoiding activate(AllWindows) raising every window.
        let fast_started = Instant::now();
        let slps_started = Instant::now();
        let slps_ok = raise_window_slps(pid, cgwid);
        let slps_elapsed = slps_started.elapsed().as_micros();

        //    The synthetic click establishes the key window: SLPS only fronts the window and
        //    process; the key state is granted by this click (macOS 14+ has no public API to
        //    move key focus across apps).
        let click_started = Instant::now();
        let click_ok = make_key_window(pid, cgwid);
        log_debug!(
            "[raise] fast stages: pid={} cgwid={} slps={} slps_us={} click={} click_us={} total_us={}",
            pid,
            cgwid,
            slps_ok,
            slps_elapsed,
            click_ok,
            click_started.elapsed().as_micros(),
            fast_started.elapsed().as_micros()
        );
        (slps_ok, click_ok)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ax_window_cache_key_in_pid, ax_window_cache_key_in_window, ax_window_cache_keys_to_drop,
        AxWindowCacheKey,
    };

    fn key(pid: i32, start: u64, cgwid: u32) -> AxWindowCacheKey {
        AxWindowCacheKey {
            pid,
            process_start_time_us: start,
            cgwid,
        }
    }

    /// The per-window sweep must match on BOTH pid and cgwid. Matching on pid alone would evict a
    /// live app's other windows; forgetting cgwid would evict nothing for a still-running app,
    /// which is the leak this sweep exists to close.
    ///
    /// It deliberately ignores `process_start_time_us`: when a pid has been recycled, an entry
    /// from the previous incarnation carries the same (pid, cgwid) and is equally dead, so
    /// dropping it is correct rather than over-eager.
    #[test]
    fn window_sweep_matches_pid_and_cgwid_only() {
        let keys = vec![
            key(10, 1, 100),
            key(10, 1, 200), // same pid+incarnation, different window -> kept
            key(10, 2, 100), // same pid+window, recycled pid -> also dropped
            key(20, 1, 100), // same window id, different pid -> kept
        ];
        let dropped =
            ax_window_cache_keys_to_drop(&keys, |k| ax_window_cache_key_in_window(k, 10, 100));
        assert_eq!(dropped, vec![key(10, 1, 100), key(10, 2, 100)]);
    }

    #[test]
    fn window_sweep_keeps_a_recycled_pids_other_windows() {
        let keys = vec![key(10, 1, 200), key(10, 1, 300)];
        let dropped =
            ax_window_cache_keys_to_drop(&keys, |k| ax_window_cache_key_in_window(k, 10, 100));
        assert!(
            dropped.is_empty(),
            "no matching window id -> nothing dropped"
        );
    }

    /// The per-process sweep keeps its original behaviour: every window of that pid goes,
    /// including stale incarnations of a recycled pid.
    #[test]
    fn pid_sweep_drops_every_window_of_that_pid() {
        let keys = vec![
            key(10, 1, 100),
            key(10, 1, 200),
            key(10, 2, 300),
            key(20, 1, 100),
        ];
        let dropped = ax_window_cache_keys_to_drop(&keys, |k| ax_window_cache_key_in_pid(k, 10));
        assert_eq!(
            dropped,
            vec![key(10, 1, 100), key(10, 1, 200), key(10, 2, 300)]
        );
    }
}

#[cfg(test)]
mod cg_key_tests {
    use super::*;

    /// Every key resolves through the static table exactly once: the pointer for a given key is
    /// stable across calls, and two different keys never share one.
    #[test]
    fn each_key_resolves_to_one_stable_cfstring() {
        let keys = [
            CgKey::Layer,
            CgKey::OwnerPid,
            CgKey::Number,
            CgKey::Bounds,
            CgKey::Alpha,
            CgKey::IsOnscreen,
            CgKey::OwnerName,
            CgKey::Name,
            CgKey::X,
            CgKey::Y,
            CgKey::Width,
            CgKey::Height,
        ];
        let mut seen: Vec<*const c_void> = Vec::new();
        for key in keys {
            let first = key.cf_static().expect("a key CFString is created");
            let second = key.cf_static().expect("the second lookup finds it");
            assert_eq!(first, second, "the same key yields the same pointer");
            assert!(
                !seen.contains(&first),
                "two distinct keys must not share one CFString"
            );
            seen.push(first);
        }
        assert_eq!(seen.len(), 12);
    }

    /// Repeated lookups must not allocate: the static path returns the held pointer and the
    /// temporary path is never taken. Asserted as pointer stability over many calls, which is the
    /// observable consequence of not creating a new object each time.
    #[test]
    fn repeated_lookups_never_create_a_new_key() {
        let baseline = CgKey::OwnerPid.cf_static().expect("created");
        for _ in 0..1000 {
            assert_eq!(CgKey::OwnerPid.cf_static(), Some(baseline));
        }
    }

    /// The static table must hold, for each variant, the CFString of THAT variant's literal.
    ///
    /// The index test below only compares two Rust lists, so swapping two entries in the static
    /// table would slip past it -- and a swapped entry is the failure that matters, because every
    /// lookup would then silently read another key. This reads the strings back and compares
    /// their contents.
    #[test]
    fn every_variant_holds_its_own_literal() {
        for key in [
            CgKey::Layer,
            CgKey::OwnerPid,
            CgKey::Number,
            CgKey::Bounds,
            CgKey::Alpha,
            CgKey::IsOnscreen,
            CgKey::OwnerName,
            CgKey::Name,
            CgKey::X,
            CgKey::Y,
            CgKey::Width,
            CgKey::Height,
        ] {
            let held = key.cf_static().expect("created");
            assert_eq!(
                cf_to_rust_string(held),
                Some(key.literal().to_string()),
                "{key:?} must hold its own literal, not another key's"
            );
        }
    }

    /// The index mapping covers exactly the array the table builds: an off-by-one here would
    /// silently hand back another key's CFString, which would make every lookup wrong.
    #[test]
    fn the_index_mapping_matches_the_table_order() {
        let ordered = [
            CgKey::Layer,
            CgKey::OwnerPid,
            CgKey::Number,
            CgKey::Bounds,
            CgKey::Alpha,
            CgKey::IsOnscreen,
            CgKey::OwnerName,
            CgKey::Name,
            CgKey::X,
            CgKey::Y,
            CgKey::Width,
            CgKey::Height,
        ];
        for (index, key) in ordered.iter().enumerate() {
            assert_eq!(key.index(), index, "{key:?} must index its own slot");
        }
    }
}

#[cfg(test)]
mod identity_write_tests {
    #[test]
    fn cancellation_during_identity_resolution_blocks_the_write() {
        assert!(!super::identity_action_allowed(true, true, false));
        assert!(!super::identity_action_allowed(false, true, true));
        assert!(!super::identity_action_allowed(true, false, true));
        assert!(super::identity_action_allowed(true, true, true));
    }
}
