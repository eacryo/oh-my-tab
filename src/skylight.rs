//! Central entry point for dlopen/dlsym. Every lazily resolved private symbol -- and every
//! public symbol the SDK has deprecated or obsoleted, which must not become a link-time
//! dependency -- goes through this module, so the dlopen boilerplate and the
//! SkyLight/HIServices/CoreGraphics paths aren't duplicated per module (thumbnail, window_server,
//! and window_collector each used to carry their own copy).

use std::collections::HashMap;
use std::ffi::{c_char, c_void, CString};
use std::sync::LazyLock;

use crate::ffi::{CFArrayCreate, CFNumberCreate, CFRelease, CGRect};

#[link(name = "System", kind = "dylib")]
extern "C" {
    fn dlopen(filename: *const c_char, mode: i32) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

const RTLD_NOW: i32 = 2;

/// The SkyLight private-framework path (window capture, lifecycle notifications,
/// and window raising all come from here).
pub(crate) const SKYLIGHT_PATH: &str =
    "/System/Library/PrivateFrameworks/SkyLight.framework/SkyLight";

/// The HIServices framework path (home of _AXUIElementGetWindow / GetProcessForPID).
pub(crate) const HISERVICES_PATH: &str = "/System/Library/Frameworks/ApplicationServices.framework/Frameworks/HIServices.framework/HIServices";

/// Path containing CoreGraphics' CGS window-geometry APIs and the obsoleted window-capture
/// entry point.
const COREGRAPHICS_PATH: &str = "/System/Library/Frameworks/CoreGraphics.framework/CoreGraphics";

/// dlopen a framework path, returning the handle (null on failure).
pub(crate) unsafe fn dlopen_path(path: &str) -> *mut c_void {
    let c = CString::new(path).unwrap();
    dlopen(c.as_ptr(), RTLD_NOW)
}

/// dlopen a framework and resolve a symbol as a function pointer; returns None if
/// either step fails. `name` is given without a trailing NUL; this appends it.
pub(crate) unsafe fn load_private_symbol<T>(framework_path: &str, name: &str) -> Option<T> {
    let handle = dlopen_path(framework_path);
    if handle.is_null() {
        return None;
    }
    let symbol = CString::new(name).unwrap();
    let pointer = dlsym(handle, symbol.as_ptr());
    if pointer.is_null() {
        None
    } else {
        Some(std::mem::transmute_copy(&pointer))
    }
}

/// Resolve a CoreGraphics symbol at runtime.
///
/// For the obsoleted public entry points (the full-window capture call): the SDK marks them
/// deprecated/obsoleted, and a link-time reference would make the app fail to launch if a future
/// macOS dropped the symbol. Resolving it here keeps the caller's fallback reachable instead.
pub(crate) unsafe fn load_coregraphics_symbol<T>(name: &str) -> Option<T> {
    load_private_symbol(COREGRAPHICS_PATH, name)
}

type CgsMainConnFn = unsafe extern "C" fn() -> u32;

// The connection ID is a process-wide constant; resolving it once is enough.
static CGS_MAIN_CONN: LazyLock<Option<u32>> = LazyLock::new(|| unsafe {
    load_private_symbol::<CgsMainConnFn>(SKYLIGHT_PATH, "CGSMainConnectionID").map(|f| f())
});

/// The process-wide WindowServer connection ID (None = the private symbol failed to
/// load; dependents should stay dormant).
pub(crate) fn cgs_main_connection() -> Option<u32> {
    *CGS_MAIN_CONN
}

type SlsWindowQueryWindowsFn = unsafe extern "C" fn(u32, *const c_void, i32) -> *const c_void;
type SlsWindowQueryResultCopyWindowsFn = unsafe extern "C" fn(*const c_void) -> *const c_void;
type SlsWindowIteratorAdvanceFn = unsafe extern "C" fn(*const c_void) -> bool;
type SlsWindowIteratorGetWindowIdFn = unsafe extern "C" fn(*const c_void) -> u32;
type SlsWindowIteratorGetParentIdFn = unsafe extern "C" fn(*const c_void) -> u32;
type SlsWindowIteratorGetSpaceTypeMaskFn = unsafe extern "C" fn(*const c_void) -> u64;
type SlsWindowIteratorGetPidFn = unsafe extern "C" fn(*const c_void) -> i32;
type SlsWindowIteratorGetAttributesFn = unsafe extern "C" fn(*const c_void) -> u64;
type SlsWindowIteratorGetTagsFn = unsafe extern "C" fn(*const c_void) -> u64;

static SLS_WINDOW_QUERY_WINDOWS: LazyLock<Option<SlsWindowQueryWindowsFn>> =
    LazyLock::new(|| unsafe { load_private_symbol(SKYLIGHT_PATH, "SLSWindowQueryWindows") });
static SLS_WINDOW_QUERY_RESULT_COPY_WINDOWS: LazyLock<Option<SlsWindowQueryResultCopyWindowsFn>> =
    LazyLock::new(|| unsafe {
        load_private_symbol(SKYLIGHT_PATH, "SLSWindowQueryResultCopyWindows")
    });
static SLS_WINDOW_ITERATOR_ADVANCE: LazyLock<Option<SlsWindowIteratorAdvanceFn>> =
    LazyLock::new(|| unsafe { load_private_symbol(SKYLIGHT_PATH, "SLSWindowIteratorAdvance") });
static SLS_WINDOW_ITERATOR_GET_WINDOW_ID: LazyLock<Option<SlsWindowIteratorGetWindowIdFn>> =
    LazyLock::new(|| unsafe { load_private_symbol(SKYLIGHT_PATH, "SLSWindowIteratorGetWindowID") });
static SLS_WINDOW_ITERATOR_GET_PARENT_ID: LazyLock<Option<SlsWindowIteratorGetParentIdFn>> =
    LazyLock::new(|| unsafe { load_private_symbol(SKYLIGHT_PATH, "SLSWindowIteratorGetParentID") });
static SLS_WINDOW_ITERATOR_GET_SPACE_TYPE_MASK: LazyLock<
    Option<SlsWindowIteratorGetSpaceTypeMaskFn>,
> = LazyLock::new(|| unsafe {
    load_private_symbol(SKYLIGHT_PATH, "SLSWindowIteratorGetSpaceTypeMask")
});
static SLS_WINDOW_ITERATOR_GET_PID: LazyLock<Option<SlsWindowIteratorGetPidFn>> =
    LazyLock::new(|| unsafe { load_private_symbol(SKYLIGHT_PATH, "SLSWindowIteratorGetPID") });
static SLS_WINDOW_ITERATOR_GET_ATTRIBUTES: LazyLock<Option<SlsWindowIteratorGetAttributesFn>> =
    LazyLock::new(|| unsafe {
        load_private_symbol(SKYLIGHT_PATH, "SLSWindowIteratorGetAttributes")
    });
static SLS_WINDOW_ITERATOR_GET_TAGS: LazyLock<Option<SlsWindowIteratorGetTagsFn>> =
    LazyLock::new(|| unsafe { load_private_symbol(SKYLIGHT_PATH, "SLSWindowIteratorGetTags") });

/// Which iterator getters this process could resolve. Every field is decided by its own symbol
/// alone, so a getter that is missing only removes its own field and never a capability an older
/// consumer already relied on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WsRowCapabilities {
    pub(crate) pid: bool,
    pub(crate) attributes: bool,
    pub(crate) tags: bool,
    pub(crate) space_type_mask: bool,
    pub(crate) parent_id: bool,
}

impl WsRowCapabilities {
    /// The mapping is the policy: no field consults another field's symbol.
    pub(crate) fn from_symbols(
        pid: bool,
        attributes: bool,
        tags: bool,
        space_type_mask: bool,
        parent_id: bool,
    ) -> Self {
        Self {
            pid,
            attributes,
            tags,
            space_type_mask,
            parent_id,
        }
    }
}

static WS_ROW_CAPABILITIES: LazyLock<WsRowCapabilities> = LazyLock::new(|| {
    WsRowCapabilities::from_symbols(
        SLS_WINDOW_ITERATOR_GET_PID.is_some(),
        SLS_WINDOW_ITERATOR_GET_ATTRIBUTES.is_some(),
        SLS_WINDOW_ITERATOR_GET_TAGS.is_some(),
        SLS_WINDOW_ITERATOR_GET_SPACE_TYPE_MASK.is_some(),
        SLS_WINDOW_ITERATOR_GET_PARENT_ID.is_some(),
    )
});

/// One batched WindowServer row. Every field is independently valid: `None` means this call could
/// not read that field, which is "unknown" and never a confirmed `false`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct WsWindowRow {
    pub(crate) window_id: u32,
    pub(crate) pid: Option<i32>,
    pub(crate) attributes: Option<u64>,
    pub(crate) tags: Option<u64>,
    pub(crate) space_type_mask: Option<u64>,
    pub(crate) parent_id: Option<u32>,
}

/// The `space_type_mask` bit that marks a window as living on a native fullscreen Space. The
/// membership pass uses it to correct a Space's kind; the collector keeps such rows in the
/// membership request so the evidence is never filtered out as "not a card".
pub(crate) const SPACE_TYPE_MASK_FULLSCREEN: u64 = 0x20;

/// The single batched query behind every row consumer. `None` = the connection, a base symbol or
/// the CF scaffolding failed (the failures each caller used to give up on); `Some(empty)` = no ids.
fn query_rows_once(window_ids: &[u32]) -> Option<HashMap<u32, WsWindowRow>> {
    let connection = cgs_main_connection()?;
    let (Some(query_windows), Some(copy_windows), Some(advance), Some(get_window_id)) = (
        *SLS_WINDOW_QUERY_WINDOWS,
        *SLS_WINDOW_QUERY_RESULT_COPY_WINDOWS,
        *SLS_WINDOW_ITERATOR_ADVANCE,
        *SLS_WINDOW_ITERATOR_GET_WINDOW_ID,
    ) else {
        return None;
    };
    let capabilities = *WS_ROW_CAPABILITIES;

    let ids: Vec<u32> = window_ids.iter().copied().filter(|id| *id != 0).collect();
    if ids.is_empty() {
        return Some(HashMap::new());
    }

    let mut number_refs = Vec::with_capacity(ids.len());
    for id in &ids {
        let value = *id as i32;
        let number = unsafe { CFNumberCreate(std::ptr::null(), 3, (&value as *const i32).cast()) };
        if number.is_null() {
            unsafe {
                for number in number_refs {
                    CFRelease(number);
                }
            }
            return None;
        }
        number_refs.push(number);
    }

    // The array is only a synchronous input to SLSWindowQueryWindows. The CFNumbers are retained
    // by this function until the query has copied the ids, so a null callback table is sufficient.
    let array = unsafe {
        CFArrayCreate(
            std::ptr::null(),
            number_refs.as_ptr(),
            number_refs.len() as isize,
            std::ptr::null(),
        )
    };
    if array.is_null() {
        unsafe {
            for number in number_refs {
                CFRelease(number);
            }
        }
        return None;
    }

    let result = unsafe { query_windows(connection, array, ids.len() as i32) };
    unsafe {
        CFRelease(array);
        for number in number_refs {
            CFRelease(number);
        }
    }
    if result.is_null() {
        return None;
    }

    let iterator = unsafe { copy_windows(result) };
    unsafe { CFRelease(result) };
    if iterator.is_null() {
        return None;
    }

    let mut rows = HashMap::with_capacity(ids.len());
    unsafe {
        while advance(iterator) {
            let window_id = get_window_id(iterator);
            // Each field is read only when its own getter resolved; a missing getter leaves the
            // field `None` (unknown) instead of a value that would read as a confirmed fact.
            let mut row = WsWindowRow {
                window_id,
                ..WsWindowRow::default()
            };
            if capabilities.pid {
                row.pid = (*SLS_WINDOW_ITERATOR_GET_PID).map(|get| get(iterator));
            }
            if capabilities.attributes {
                row.attributes = (*SLS_WINDOW_ITERATOR_GET_ATTRIBUTES).map(|get| get(iterator));
            }
            if capabilities.tags {
                row.tags = (*SLS_WINDOW_ITERATOR_GET_TAGS).map(|get| get(iterator));
            }
            if capabilities.space_type_mask {
                row.space_type_mask =
                    (*SLS_WINDOW_ITERATOR_GET_SPACE_TYPE_MASK).map(|get| get(iterator));
            }
            if capabilities.parent_id {
                row.parent_id = (*SLS_WINDOW_ITERATOR_GET_PARENT_ID).map(|get| get(iterator));
            }
            rows.insert(window_id, row);
        }
        CFRelease(iterator);
    }
    Some(rows)
}

/// One batched WindowServer query for the requested windows: every readable field at once.
pub(crate) fn window_rows(window_ids: &[u32]) -> HashMap<u32, WsWindowRow> {
    query_rows_once(window_ids).unwrap_or_default()
}

/// C ABI layout of CGAffineTransform; used only for read-only WindowServer queries.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(crate) struct CGAffineTransform {
    pub(crate) a: f64,
    pub(crate) b: f64,
    pub(crate) c: f64,
    pub(crate) d: f64,
    pub(crate) tx: f64,
    pub(crate) ty: f64,
}

type CgsGetCatenatedWindowTransformFn = unsafe extern "C" fn(u32, u32, *mut CGAffineTransform);
type CgsGetWindowTransformFn = unsafe extern "C" fn(u32, u32, *mut CGAffineTransform) -> i32;
type CgsGetOnscreenWindowBoundsFn = unsafe extern "C" fn(u32, u32, *mut CGRect) -> i32;

static CGS_GET_CATENATED_WINDOW_TRANSFORM: LazyLock<Option<CgsGetCatenatedWindowTransformFn>> =
    LazyLock::new(|| unsafe {
        load_private_symbol::<CgsGetCatenatedWindowTransformFn>(
            COREGRAPHICS_PATH,
            "CGSGetCatenatedWindowTransform",
        )
    });
static CGS_GET_WINDOW_TRANSFORM: LazyLock<Option<CgsGetWindowTransformFn>> =
    LazyLock::new(|| unsafe {
        load_private_symbol::<CgsGetWindowTransformFn>(COREGRAPHICS_PATH, "CGSGetWindowTransform")
    });
static CGS_GET_ONSCREEN_WINDOW_BOUNDS: LazyLock<Option<CgsGetOnscreenWindowBoundsFn>> =
    LazyLock::new(|| unsafe {
        load_private_symbol::<CgsGetOnscreenWindowBoundsFn>(
            COREGRAPHICS_PATH,
            "CGSGetOnscreenWindowBounds",
        )
    });

/// Query a window's concatenated transform and its current onscreen bounds.
pub(crate) fn cgs_window_presentation_geometry(
    connection: u32,
    window_id: u32,
) -> Option<(CGAffineTransform, CGRect)> {
    let bounds_fn = (*CGS_GET_ONSCREEN_WINDOW_BOUNDS)?;
    let mut transform = CGAffineTransform {
        a: 1.0,
        b: 0.0,
        c: 0.0,
        d: 1.0,
        tx: 0.0,
        ty: 0.0,
    };
    let mut onscreen_bounds = CGRect {
        x: 0.0,
        y: 0.0,
        w: 0.0,
        h: 0.0,
    };
    unsafe {
        // Concatenated transform includes the movement-group/parent transform used by
        // WindowServer animations. Fall back to the direct window transform if the
        // stronger private symbol is absent on a future macOS release.
        if let Some(transform_fn) = *CGS_GET_CATENATED_WINDOW_TRANSFORM {
            transform_fn(connection, window_id, &mut transform);
        } else {
            let transform_fn = (*CGS_GET_WINDOW_TRANSFORM)?;
            if transform_fn(connection, window_id, &mut transform) != 0 {
                return None;
            }
        }
        if bounds_fn(connection, window_id, &mut onscreen_bounds) != 0 {
            return None;
        }
    }
    Some((transform, onscreen_bounds))
}
