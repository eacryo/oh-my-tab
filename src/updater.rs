//! Sparkle 2 updater integration.
//!
//! Sparkle is loaded dynamically instead of being linked at Rust build time. This keeps
//! `cargo run`/unit tests usable on a checkout that does not contain the native framework yet,
//! while a bundled `.app` automatically gets the real updater when `Sparkle.framework` is copied
//! into `Contents/Frameworks`.

use crate::callback_guard;
use crate::ffi::{
    bundle_info_string, class_addMethod, make_nsstring, objc_allocateClassPair, objc_msgSend,
    objc_msgSendSuper, objc_registerClassPair, CallbackTarget, ObjcSuper,
};
use crate::i18n::{t, tf};
use crate::skylight;
use crate::{ffi::release_obj, log_debug, log_info};
use objc2::runtime::{AnyClass, AnyObject, Bool, Sel};
use objc2::{class, msg_send, sel};
use objc2_foundation::{NSPoint, NSRange, NSRect, NSSize};
use std::ffi::{c_char, c_void, CStr, CString};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

// objc_msgSend / objc_msgSendSuper / dlopen now live in ffi.rs and skylight.rs.

/// Sparkle keeps the updater and its user driver alive for the lifetime of the process. The
/// framework handle must remain open as well; unloading an Objective-C framework while its
/// objects are alive is unsafe.
struct UpdaterState {
    _framework_handle: *mut c_void,
    updater: *mut AnyObject,
}

unsafe impl Send for UpdaterState {}
unsafe impl Sync for UpdaterState {}

static STATE: OnceLock<Mutex<Option<UpdaterState>>> = OnceLock::new();

fn state() -> &'static Mutex<Option<UpdaterState>> {
    STATE.get_or_init(|| Mutex::new(None))
}

/// The custom progress window is owned by the user driver until Sparkle reports a result.
///
/// The pointers are erased to `usize` so this struct needs no `unsafe impl Send`/`Sync` of its own.
/// That is an erasure, not a guarantee: nothing about the integer makes the object behind it safe to
/// touch off the main thread, and the object is not retained by this struct -- the user driver, the
/// timer or AppKit owns it, which is why a stale value here is a dangling pointer rather than a
/// borrow error. What holds is narrower than "it is Send": every borrow of this struct is taken on
/// the main thread, and the objects are created and invalidated in the same place. Storing an
/// integer instead of a pointer must not be read as proof of thread safety.
struct UpdateUiState {
    window: usize,
    /// Where the visible prompt was actually rendered: `true` inside the About page's host, `false` in the
    /// standalone window. Recorded when the prompt is rendered, not recomputed later: the settings window can
    /// be shown or hidden while a prompt is up (the startup warm-up registers the host before the window is
    /// ever shown), and the focus request and the teardown must both follow where the prompt really is.
    prompt_inline: bool,
    host_view: usize,
    host_window: usize,
    check_button: usize,
    check_loading_timer: usize,
    check_loading_frame: usize,
    cancellation: usize,
    acknowledgement: usize,
    update_reply: usize,
    information_url: String,
    /// The prompt kind currently on screen (0 available, 1 downloaded, 2 installing, 3 information
    /// only; -1 when none). The Skip button means "skip this version" during discovery and "cancel
    /// the installation" once one is scheduled; the Finder-extension restore transaction must only
    /// be revoked for the latter.
    prompt_kind: isize,
    /// The build this prompt's installation would install, so an install-phase Skip revokes only
    /// that update's restore transaction.
    prompt_target_build: String,
    permission_reply: usize,
    retry_termination: usize,
    waiting_for_quit: bool,
    progress: usize,
    status_label: usize,
    cancel_button: usize,
    expected_length: u64,
    received_length: u64,
}

static UPDATE_UI_STATE: LazyLock<Mutex<UpdateUiState>> = LazyLock::new(|| {
    Mutex::new(UpdateUiState {
        window: 0,
        prompt_inline: false,
        host_view: 0,
        host_window: 0,
        check_button: 0,
        check_loading_timer: 0,
        check_loading_frame: 0,
        cancellation: 0,
        acknowledgement: 0,
        update_reply: 0,
        information_url: String::new(),
        prompt_kind: -1,
        prompt_target_build: String::new(),
        permission_reply: 0,
        retry_termination: 0,
        waiting_for_quit: false,
        progress: 0,
        status_label: 0,
        cancel_button: 0,
        expected_length: 0,
        received_length: 0,
    })
});

/// When the last inline "checking" phase began, for a timeout fallback so the button never gets
/// stuck if Sparkle never calls back.
static CHECK_TIMER: LazyLock<Mutex<Option<Instant>>> = LazyLock::new(|| Mutex::new(None));

const CHECK_TIMEOUT: Duration = Duration::from_secs(20);
const INLINE_UPDATE_HEIGHT: f64 = 140.0;
const UPDATE_RELEASE_NOTES_MAX_HEIGHT: f64 = 180.0;
/// Layout width of the release-notes document in the standalone window's coordinate space. The
/// inline host scales this to the width it installs the view at, and the text view is built and
/// measured at that scaled width (see [`release_notes_measured_width`]).
const RELEASE_NOTES_LAYOUT_WIDTH: f64 = 576.0;
const CHECK_LOADING_FRAMES: [&str; 8] = ["⣾", "⣽", "⣻", "⢿", "⡿", "⣟", "⣯", "⣷"];
const CHECK_LOADING_CYCLE_SECONDS: f64 = 1.0;

const RELEASE_NOTES_LOCALE_END: &str = "<!-- /locale -->";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UpdatePromptKind {
    Available,
    Downloaded,
    Installing,
    InformationOnly,
}

fn update_prompt_kind(stage: isize, information_only: bool) -> UpdatePromptKind {
    if information_only {
        return UpdatePromptKind::InformationOnly;
    }
    match stage {
        1 => UpdatePromptKind::Downloaded,
        2 => UpdatePromptKind::Installing,
        _ => UpdatePromptKind::Available,
    }
}

fn is_safe_update_info_url(url: &str) -> bool {
    url.get(..8)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://"))
}

/// The defining class of the Sparkle driver subclass. `register_once` owns the slot, so the
/// class is built once even if `custom_driver_class` is re-entered.
///
/// It is the *defined* class, not the superclass: `ObjcSuper::for_defined_class` derives the
/// superclass from it, because `objc_super.super_class` must be the class the search starts at
/// (the superclass of the class that defined the override).
static CUSTOM_DRIVER_DEFINED_CLASS: OnceLock<crate::ffi::StaticClass> = OnceLock::new();
static CHECK_LOADING_TIMER_TARGET: OnceLock<CallbackTarget> = OnceLock::new();

unsafe fn send_id(receiver: *mut AnyObject, selector: Sel) -> *mut AnyObject {
    type Fn = unsafe extern "C" fn(*mut AnyObject, Sel) -> *mut AnyObject;
    let f: Fn = std::mem::transmute(objc_msgSend as *const ());
    f(receiver, selector)
}

unsafe fn send_id4(
    receiver: *mut AnyObject,
    selector: Sel,
    first: *mut AnyObject,
    second: *mut AnyObject,
    third: *mut AnyObject,
    fourth: *mut AnyObject,
) -> *mut AnyObject {
    type Fn = unsafe extern "C" fn(
        *mut AnyObject,
        Sel,
        *mut AnyObject,
        *mut AnyObject,
        *mut AnyObject,
        *mut AnyObject,
    ) -> *mut AnyObject;
    let f: Fn = std::mem::transmute(objc_msgSend as *const ());
    f(receiver, selector, first, second, third, fourth)
}

unsafe fn send_void_bool(receiver: *mut AnyObject, selector: Sel, value: bool) {
    type Fn = unsafe extern "C" fn(*mut AnyObject, Sel, bool);
    let f: Fn = std::mem::transmute(objc_msgSend as *const ());
    f(receiver, selector, value)
}

unsafe fn send_bool_ptr(receiver: *mut AnyObject, selector: Sel, value: *mut c_void) -> bool {
    type Fn = unsafe extern "C" fn(*mut AnyObject, Sel, *mut c_void) -> bool;
    let f: Fn = std::mem::transmute(objc_msgSend as *const ());
    f(receiver, selector, value)
}

fn framework_candidates() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Ok(executable) = std::env::current_exe() {
        if let Some(contents) = executable.parent().and_then(Path::parent) {
            paths.push(contents.join("Frameworks/Sparkle.framework/Sparkle"));
            paths.push(contents.join("PrivateFrameworks/Sparkle.framework/Sparkle"));
        }
    }

    paths.push(PathBuf::from(
        "/Library/Frameworks/Sparkle.framework/Sparkle",
    ));
    paths
}

unsafe fn load_framework() -> *mut c_void {
    // The class may already be registered when a host app loaded Sparkle for us.
    if AnyClass::get(c"SPUStandardUserDriver").is_some() {
        return std::ptr::null_mut();
    }

    for path in framework_candidates() {
        let path_string = path.to_string_lossy();
        let handle = skylight::dlopen_path(&path_string);
        if !handle.is_null() {
            return handle;
        }
    }
    std::ptr::null_mut()
}

unsafe fn call_super_no_arguments(receiver: *mut c_void, selector: Sel) {
    type Fn = unsafe extern "C" fn(*mut ObjcSuper, Sel);
    let defined = *CUSTOM_DRIVER_DEFINED_CLASS
        .get()
        .expect("Sparkle custom user-driver class is initialized");
    let mut objc_super = ObjcSuper::for_defined_class(receiver, defined);
    let f: Fn = std::mem::transmute(objc_msgSendSuper as *const ());
    f(&mut objc_super, selector);
}

#[repr(C)]
struct BlockLiteral {
    _isa: *mut c_void,
    _flags: i32,
    _reserved: i32,
    invoke: unsafe extern "C" fn(*mut c_void),
}

#[repr(C)]
struct ChoiceReplyBlockLiteral {
    _isa: *mut c_void,
    _flags: i32,
    _reserved: i32,
    invoke: unsafe extern "C" fn(*mut c_void, isize),
}

#[repr(C)]
struct ObjectReplyBlockLiteral {
    _isa: *mut c_void,
    _flags: i32,
    _reserved: i32,
    invoke: unsafe extern "C" fn(*mut c_void, *mut c_void),
}

unsafe fn copy_block(block: *mut c_void) -> *mut c_void {
    if block.is_null() {
        return std::ptr::null_mut();
    }
    send_id(block as *mut AnyObject, sel!(copy)) as *mut c_void
}

unsafe fn release_block(block: usize) {
    if block != 0 {
        release_obj(block as *mut AnyObject);
    }
}

unsafe fn invoke_block(block: usize) {
    if block != 0 {
        let literal = block as *mut BlockLiteral;
        ((*literal).invoke)(literal as *mut c_void);
    }
}

unsafe fn invoke_choice_reply(block: usize, choice: isize) {
    if block != 0 {
        let literal = block as *mut ChoiceReplyBlockLiteral;
        ((*literal).invoke)(literal as *mut c_void, choice);
    }
}

unsafe fn invoke_object_reply(block: usize, object: *mut c_void) {
    if block != 0 {
        let literal = block as *mut ObjectReplyBlockLiteral;
        ((*literal).invoke)(literal as *mut c_void, object);
    }
}

unsafe fn nsstring_to_string(value: *mut AnyObject) -> String {
    if value.is_null() {
        return String::new();
    }
    let utf8: *const c_char = msg_send![value, UTF8String];
    if utf8.is_null() {
        return String::new();
    }
    CStr::from_ptr(utf8).to_string_lossy().into_owned()
}

unsafe fn set_string_value(object: *mut AnyObject, value: &str) {
    let value_ns = make_nsstring(value);
    let _: () = msg_send![object, setStringValue: value_ns];
    crate::ffi::CFRelease(value_ns as *const c_void);
}

/// Read the current bundle's SUFeedURL from Info.plist; empty when absent. The log uses this so it
/// reflects the feed Sparkle actually reads from the host bundle instead of a misleading constant.
unsafe fn bundle_feed_url() -> String {
    let bundle = send_id(
        class!(NSBundle) as *const _ as *mut AnyObject,
        sel!(mainBundle),
    );
    let key_ns = make_nsstring("SUFeedURL");
    let value: *mut AnyObject = msg_send![bundle, objectForInfoDictionaryKey: key_ns];
    crate::ffi::CFRelease(key_ns as *const c_void);
    nsstring_to_string(value)
}

// bundle_info_string now lives in ffi.rs

/// Record the useful NSError fields so network failures are not reduced to a generic label.
unsafe fn log_sparkle_error(context: &str, error: *mut c_void) {
    if error.is_null() {
        return;
    }

    let error = error as *mut AnyObject;
    let domain: *mut AnyObject = msg_send![error, domain];
    let code: isize = msg_send![error, code];
    let localized_description: *mut AnyObject = msg_send![error, localizedDescription];
    let description: *mut AnyObject = msg_send![error, description];
    let user_info: *mut AnyObject = msg_send![error, userInfo];
    let failing_url = if user_info.is_null() {
        String::new()
    } else {
        let key = make_nsstring("NSErrorFailingURLStringKey");
        let value: *mut AnyObject = msg_send![user_info, objectForKey: key];
        crate::ffi::CFRelease(key as *const c_void);
        nsstring_to_string(value)
    };

    log_info!(
        "Sparkle {}: NSError domain='{}' code={} localizedDescription='{}' description='{}' failingURL='{}'",
        context,
        nsstring_to_string(domain),
        code,
        nsstring_to_string(localized_description),
        nsstring_to_string(description),
        failing_url
    );
}

/// Record the bundle and proxy environment used by Sparkle without logging proxy URLs or secrets.
fn log_update_network_context() {
    let feed_url = unsafe { bundle_feed_url() };
    let bundle_version = unsafe { bundle_info_string("CFBundleVersion") };
    log_debug!(
        "Sparkle update request context: feed={}, bundle-version={}",
        feed_url,
        bundle_version
    );
}

unsafe fn app_display_name() -> String {
    let bundle = send_id(
        class!(NSBundle) as *const _ as *mut AnyObject,
        sel!(mainBundle),
    );
    for key in ["CFBundleDisplayName", "CFBundleName"] {
        let key_ns = make_nsstring(key);
        let value: *mut AnyObject = msg_send![bundle, objectForInfoDictionaryKey: key_ns];
        crate::ffi::CFRelease(key_ns as *const c_void);
        let value = nsstring_to_string(value);
        if !value.is_empty() {
            return value;
        }
    }
    "Oh My Tab".to_string()
}

/// Render target: the About page host view when inline, else a standalone window.
#[derive(Clone, Copy)]
struct RenderTarget {
    /// Points at the host view when inline, null otherwise.
    host: *mut AnyObject,
    /// The parent view receiving subviews (host or window contentView).
    parent: *mut AnyObject,
    /// Inline host width; 0 for standalone windows (use the window's native coordinates).
    width: f64,
}

/// Whether an update step renders inline, i.e. inside the About page's host view.
///
/// Both conditions are required: the host must be REGISTERED (it is registered when the About page is built,
/// which happens the first time the settings window exists) and that page must be the one actually ON SCREEN.
/// Registering alone used to decide it, so a settings window that had been built and then closed kept
/// capturing every prompt into a hidden view, and a prewarmed window (built at launch, not yet shown) would
/// have captured them all from startup; "the window is visible" is not enough either, because a user sitting
/// on the Clipboard page would have the prompt written into a page they cannot see. Pure, so the four
/// combinations are testable.
fn prefers_inline(host_registered: bool, about_page_visible: bool) -> bool {
    host_registered && about_page_visible
}

/// E2E: whether the next update step would render inline right now.
pub(crate) fn e2e_update_target_is_inline() -> bool {
    let host_registered = UPDATE_UI_STATE.lock().unwrap().host_view != 0;
    prefers_inline(host_registered, crate::settings::about_page_is_visible())
}

/// Decide the render target: inline when a host is registered AND the settings window is showing, else
/// fall back to a window. Inline sizes the host to the screen's required height, keeping its top fixed
/// below the check button row so the top-down flip is compact without extra blank.
unsafe fn render_target(window_h: f64) -> RenderTarget {
    let inline = e2e_update_target_is_inline();
    // The decision is recorded, not just returned: this prompt's focus request and teardown read it back.
    UPDATE_UI_STATE.lock().unwrap().prompt_inline = inline;
    if !inline {
        return RenderTarget {
            host: std::ptr::null_mut(),
            parent: std::ptr::null_mut(),
            width: 0.0,
        };
    }
    let ui = UPDATE_UI_STATE.lock().unwrap();
    if ui.host_view != 0 {
        unsafe {
            let frame: NSRect = msg_send![ui.host_view as *mut AnyObject, frame];
            log_info!(
                "[update-inline] host frame w={:.1} h={:.1}",
                frame.size.width,
                frame.size.height
            );
        }
        // Host coordinates start at (0,0); width is the host frame width, so inline layout fits.
        // When hosted inline, expand the card to this screen's height and size the host to match,
        // keeping the host top fixed so the top-down flip is exact.
        crate::settings::expand_update_section(window_h);
        let frame: NSRect = msg_send![ui.host_view as *mut AnyObject, frame];
        log_info!(
            "[update-inline] after expand: requested_h={:.1} host_h={:.1}",
            window_h,
            frame.size.height
        );
        RenderTarget {
            host: ui.host_view as *mut AnyObject,
            parent: ui.host_view as *mut AnyObject,
            width: frame.size.width,
        }
    } else {
        RenderTarget {
            host: std::ptr::null_mut(),
            parent: std::ptr::null_mut(),
            width: 0.0,
        }
    }
}

/// The layout scale for the prompt about to be rendered, from the same rule the render target uses: a prompt
/// going into a standalone window is laid out at that window's own width (scale 1.0) even while a host view is
/// registered. Measuring it at the host's ratio installed a different width than it measured, which the
/// release-notes document width depends on.
unsafe fn prompt_layout_scale(window_w: f64) -> f64 {
    let inline = e2e_update_target_is_inline();
    let host_w = if inline {
        let ui = UPDATE_UI_STATE.lock().unwrap();
        if ui.host_view == 0 {
            0.0
        } else {
            let frame: NSRect = msg_send![ui.host_view as *mut AnyObject, frame];
            frame.size.width
        }
    } else {
        0.0
    };
    prompt_layout_scale_for(inline, host_w, window_w)
}

/// The scale itself, pure: 1.0 for a standalone prompt, the host ratio for an inline one.
fn prompt_layout_scale_for(inline: bool, host_w: f64, window_w: f64) -> f64 {
    if !inline || host_w <= 0.0 {
        1.0
    } else {
        inline_layout_scale(host_w, window_w)
    }
}

/// Ratio from the standalone window's layout width to the inline host width. Inline frames are
/// authored at `window_w` and every width that has to agree with the installed geometry derives its
/// scale from here, so `add_control` and the release-notes measurement cannot drift apart.
fn inline_layout_scale(host_width: f64, window_w: f64) -> f64 {
    if host_width <= 0.0 || window_w <= 0.0 {
        1.0
    } else {
        (host_width / window_w).max(0.1)
    }
}

/// Width the release-notes text view and its container are built and measured at.
///
/// [`release_notes_measured_width`] is its only constructor, so `make_release_notes_view` cannot be
/// handed the unscaled layout width: `add_control` installs the frame scaled by the host/window
/// ratio, and building at the layout width lays the document out for a container wider than the
/// host's clip view.
#[derive(Clone, Copy)]
struct ReleaseNotesMeasuredWidth(f64);

impl ReleaseNotesMeasuredWidth {
    fn points(self) -> f64 {
        self.0
    }
}

/// The width the inline host installs the release-notes view at. Measuring at
/// [`RELEASE_NOTES_LAYOUT_WIDTH`] instead lays the document out for a container wider than the host's
/// clip view; whether AppKit then clips the document or reflows it into the frozen frame height has
/// not been confirmed at runtime, so this keeps the document and its viewport the same width.
fn release_notes_measured_width(layout_scale: f64) -> ReleaseNotesMeasuredWidth {
    ReleaseNotesMeasuredWidth(RELEASE_NOTES_LAYOUT_WIDTH * layout_scale)
}

/// The prompt's text column, and everything the title and message layouts are derived from.
///
/// It was two independent pairs of numbers: the label views were built 576pt wide by 32pt from
/// each side, while the release-notes document above them was built at
/// `RELEASE_NOTES_LAYOUT_WIDTH` (576pt) by itself. Naming the column once keeps the three from
/// drifting apart when the window width changes.
/// The standalone update prompt's window width; inline it is the width every authored frame is
/// scaled from.
const PROMPT_WINDOW_W: f64 = 640.0;
const PROMPT_COLUMN_X: f64 = 32.0;
/// Its width repeats `RELEASE_NOTES_LAYOUT_WIDTH`; the test below asserts the two agree, and the
/// library build itself never reads it.
#[cfg_attr(not(test), allow(dead_code))]
const PROMPT_COLUMN_W: f64 = 576.0;
/// The title's line box at `FONT_PAGE_TITLE` (26pt) with the title line-height ratio.
const PROMPT_TITLE_LINE_H: f64 = 32.0;
/// The title's box as laid out in the standalone window, top-left based on the x axis only (y is
/// resolved by the caller). Pure, so a test can assert where the label actually lands.
fn prompt_title_layout_frame(window_w: f64, title_y: f64) -> NSRect {
    NSRect::new(
        NSPoint::new(PROMPT_COLUMN_X, title_y),
        NSSize::new(window_w - PROMPT_COLUMN_X * 2.0, PROMPT_TITLE_LINE_H),
    )
}

/// The box the prompt's title needs, measured before the standalone window is sized.
///
/// `layout_width` is the width the label is AUTHORED at; `layout_scale` is the factor `add_control`
/// installs its frame with. An inline prompt is scaled down to the host width and keeps its height,
/// so the width the text actually wraps at is the product — measuring at the authored width would
/// keep a title that wraps in the host one line tall. At scale 1.0 both are the window width.
///
/// A one-line result keeps the title's line box (`PROMPT_TITLE_LINE_H`). Extra lines add their own
/// line height, because the label has no paragraph style: its lines take the font's natural height,
/// not the title ratio the one-line box was drawn for. A measurement that fails falls back to the
/// one-line box, which is the geometry this prompt had before it could wrap.
unsafe fn prompt_title_box(text: &str, layout_width: f64, layout_scale: f64) -> (NSRect, f64, f64) {
    let width = (layout_width * layout_scale).max(1.0);
    let height = prompt_title_height_at(text, width);
    let authored = NSRect::new(
        NSPoint::new(PROMPT_COLUMN_X, 0.0),
        NSSize::new(layout_width, height),
    );
    (authored, width, height)
}

/// The wrapped height of `text` at `wrap_width`, which is the width `prompt_title_box` derives
/// from the authored width and the install scale.
unsafe fn prompt_title_height_at(text: &str, wrap_width: f64) -> f64 {
    debug_assert!(wrap_width > 0.0);
    // The paragraph style carries the title font, the word-wrapping mode and the height, and the
    // attributed string is built by hand. The height then never needs a view at all, so it can be
    // measured by a plain unit test; only the prompt's own AppKit object graph is main-thread.
    let text_ns = make_nsstring(text);
    let attributed: *mut AnyObject = msg_send![class!(NSMutableAttributedString), alloc];
    let attributed: *mut AnyObject = msg_send![attributed, initWithString: text_ns];
    crate::ffi::CFRelease(text_ns as *const c_void);
    if attributed.is_null() {
        return PROMPT_TITLE_LINE_H;
    }
    let line_h = title_natural_line_height();
    apply_title_attributes(attributed, line_h);
    let extra_lines = match crate::settings::widgets::textkit_line_fragments(attributed, wrap_width)
    {
        Some((_, fragments)) if fragments.len() > 1 => fragments.len() - 1,
        _ => 0,
    };
    release_obj(attributed);
    // No view is created on any branch: the one-line box plus one natural line height per extra
    // line. This is an upper bound on what the label draws, never a shortage -- the two-line CJK
    // title that prompted this needed 56pt at 460.8pt and is given 63pt.
    (PROMPT_TITLE_LINE_H + line_h * extra_lines as f64).ceil()
}

/// The title's text attributes: the page-title font, word wrapping and the natural line height.
/// Split out of `prompt_title_height_at` so the height is measurable without a view.
unsafe fn apply_title_attributes(attributed: *mut AnyObject, line_h: f64) {
    let length: usize = msg_send![attributed, length];
    if length == 0 {
        return;
    }
    let font: *mut AnyObject =
        msg_send![class!(NSFont), boldSystemFontOfSize: crate::theme::FONT_PAGE_TITLE];
    let paragraph: *mut AnyObject = msg_send![class!(NSMutableParagraphStyle), alloc];
    let paragraph: *mut AnyObject = msg_send![paragraph, init];
    let _: () = msg_send![paragraph, setLineBreakMode: 0isize]; // NSLineBreakByWordWrapping
    let _: () = msg_send![paragraph, setMinimumLineHeight: line_h];
    let _: () = msg_send![paragraph, setMaximumLineHeight: line_h];
    let font_key = make_nsstring("NSFont");
    let paragraph_key = make_nsstring("NSParagraphStyle");
    let range = NSRange::new(0, length);
    let _: () = msg_send![
        attributed,
        addAttribute: font_key,
        value: font,
        range: range
    ];
    let _: () = msg_send![
        attributed,
        addAttribute: paragraph_key,
        value: paragraph,
        range: range
    ];
    crate::ffi::CFRelease(font_key as *const c_void);
    crate::ffi::CFRelease(paragraph_key as *const c_void);
    release_obj(paragraph);
}

/// One natural line of the title font: ascent plus descent plus leading, the height an unstyled
/// wrapped line actually occupies. Falls back to `PROMPT_TITLE_LINE_H` when the font cannot be
/// created, so the caller always gets a usable number.
unsafe fn title_natural_line_height() -> f64 {
    let font: *mut AnyObject =
        msg_send![class!(NSFont), boldSystemFontOfSize: crate::theme::FONT_PAGE_TITLE];
    if font.is_null() {
        return PROMPT_TITLE_LINE_H;
    }
    let ascender: f64 = msg_send![font, ascender];
    let descender: f64 = msg_send![font, descender];
    let leading: f64 = msg_send![font, leading];
    let height = (ascender - descender + leading).ceil();
    if height.is_finite() && height > 0.0 {
        height
    } else {
        PROMPT_TITLE_LINE_H
    }
}

/// The factor `add_control` installs an authored frame with: 1.0 standalone, the host/window ratio
/// inline.
fn prompt_install_scale(window_w: f64) -> f64 {
    let inline = e2e_update_target_is_inline();
    prompt_install_scale_from(inline, prompt_host_width(inline), window_w)
}

/// The host view's width, or 0 when the prompt is not inline (or no host is registered yet).
fn prompt_host_width(inline: bool) -> f64 {
    if !inline {
        return 0.0;
    }
    let ui = UPDATE_UI_STATE.lock().unwrap();
    if ui.host_view == 0 {
        return 0.0;
    }
    let frame: NSRect = unsafe { msg_send![ui.host_view as *mut AnyObject, frame] };
    frame.size.width
}

/// The scale \`add_control\` installs an authored frame with, from the readings that decide it.
///
/// Pure, and the only place the denominator is chosen: it is THIS prompt's authored width, not one
/// shared constant. The update flow builds 520, 560 and 640pt windows, so dividing all of them by
/// 640 measured a 560pt window's heading at a width it never installs at.
fn prompt_install_scale_from(inline: bool, host_w: f64, window_w: f64) -> f64 {
    prompt_layout_scale_for(inline, host_w, window_w)
}

/// The authored width behind an installed one: the inverse of `scale_frame`'s width scaling.
fn unscale_installed_width(installed_w: f64, scale: f64) -> f64 {
    if scale > 0.0 && scale.is_finite() {
        installed_w / scale
    } else {
        installed_w
    }
}

/// The heading box for a prompt of `window_w`: the prompt's text column, as many lines tall as
/// `text` needs at the width the heading is installed at.
/// The width a prompt heading wraps at: its authored column times the install scale of
/// THAT prompt.
///
/// Pure, so the test can assert the product uses the prompt's own width rather than one
/// shared denominator. `prompt_heading_frame` is its only production caller.
fn prompt_heading_wrap_width(window_w: f64, install_scale: f64) -> f64 {
    let column_w = window_w - PROMPT_COLUMN_X * 2.0;
    (column_w * install_scale).max(1.0)
}
unsafe fn prompt_heading_frame(window_w: f64, y: f64, text: &str, font_size: f64) -> NSRect {
    let column_w = window_w - PROMPT_COLUMN_X * 2.0;
    let wrap_w = prompt_heading_wrap_width(window_w, prompt_install_scale(window_w));
    let height = heading_height_at(text, wrap_w, font_size);
    NSRect::new(
        NSPoint::new(PROMPT_COLUMN_X, y),
        NSSize::new(column_w, height),
    )
}

/// Height `text` needs at `wrap_w`: one line box, plus one line height per line it wraps to.
///
/// This is an upper bound on what the label draws rather than a pixel-exact match: the label has
/// no paragraph style, so a second line takes the field's own line height, which is slightly
/// shorter than the title ratio. A taller box than needed shows the text; the truncated box this
/// replaces did not.
unsafe fn heading_height_at(text: &str, wrap_w: f64, font_size: f64) -> f64 {
    let line_h = crate::theme::line_height(font_size, crate::theme::LINE_HEIGHT_TITLE_RATIO);
    let text_ns = make_nsstring(text);
    let attributed: *mut AnyObject = msg_send![class!(NSMutableAttributedString), alloc];
    let attributed: *mut AnyObject = msg_send![attributed, initWithString: text_ns];
    crate::ffi::CFRelease(text_ns as *const c_void);
    if attributed.is_null() {
        return line_h;
    }
    let font: *mut AnyObject = msg_send![class!(NSFont), systemFontOfSize: font_size, weight: crate::theme::FONT_WEIGHT_BOLD];
    let length: usize = msg_send![attributed, length];
    if length > 0 {
        let font_key = make_nsstring("NSFont");
        let _: () = msg_send![
            attributed,
            addAttribute: font_key,
            value: font,
            range: NSRange::new(0, length)
        ];
        crate::ffi::CFRelease(font_key as *const c_void);
    }
    let extra_lines = match crate::settings::widgets::textkit_line_fragments(attributed, wrap_w) {
        Some((_, fragments)) if fragments.len() > 1 => fragments.len() - 1,
        _ => 0,
    };
    release_obj(attributed);
    (line_h * (extra_lines + 1) as f64).ceil()
}

/// Build a prompt's heading field that fills the column and wraps instead of truncating.
///
/// Every prompt used to lay its heading out by hand with a width and height of its own (456, 496
/// or 576pt by 28 or 32pt, five values in four constructors). A width below the text's natural
/// length then cut the heading off mid-character, and the default line-break mode made the cut
/// silent. The override is left to the caller only where a prompt deliberately draws a different
/// type role (the checking and ready-to-install windows use the sidebar-title font).
unsafe fn prompt_heading_field(
    text: &str,
    frame: NSRect,
    font_size: f64,
    weight: f64,
) -> *mut AnyObject {
    let field: *mut AnyObject = msg_send![class!(NSTextField), alloc];
    let field: *mut AnyObject = msg_send![field, initWithFrame: frame];
    let text_ns = make_nsstring(text);
    let _: () = msg_send![field, setStringValue: text_ns];
    crate::ffi::CFRelease(text_ns as *const c_void);
    let _: () = msg_send![field, setBezeled: false];
    let _: () = msg_send![field, setDrawsBackground: false];
    let _: () = msg_send![field, setEditable: false];
    let _: () = msg_send![field, setSelectable: false];
    let _: () = msg_send![field, setAlignment: 1isize]; // centered
    let font: *mut AnyObject =
        msg_send![class!(NSFont), systemFontOfSize: font_size, weight: weight];
    let _: () = msg_send![field, setFont: font];
    let _: () = msg_send![field, setUsesSingleLineMode: false];
    let _: () = msg_send![field, setLineBreakMode: 0isize]; // NSLineBreakByWordWrapping
    if msg_send![field, respondsToSelector: sel!(setMaximumNumberOfLines:)] {
        let _: () = msg_send![field, setMaximumNumberOfLines: 0isize];
    }
    field
}

/// Map a standalone-window frame onto the host width, scaling x and width proportionally.
fn scale_frame(target: RenderTarget, window_w: f64, frame: NSRect) -> NSRect {
    if target.host.is_null() || window_w <= 0.0 {
        return frame;
    }
    let scale = inline_layout_scale(target.width, window_w);
    NSRect::new(
        NSPoint::new(frame.origin.x * scale, frame.origin.y),
        NSSize::new(frame.size.width * scale, frame.size.height),
    )
}

/// Add a control to the render target; inline scales its frame to the host width, sizes the host to
/// this screen's height, and flips the window's bottom-up y to the host's top-down so titles sit
/// near the host top and buttons near the bottom, compactly starting below the check button row.
unsafe fn add_control(
    target: RenderTarget,
    window_w: f64,
    control: *mut AnyObject,
    frame: NSRect,
    parent: *mut AnyObject,
) {
    if !target.host.is_null() {
        let _: () = msg_send![target.host, setHidden: false];
        let scaled = scale_frame(target, window_w, frame);
        let host_frame: NSRect = msg_send![target.host, frame];
        let host_h = host_frame.size.height;
        // Flip the window's bottom-up y to the host's top-down: titles near the top, buttons near
        // the bottom, content flowing below the check-button row.
        let flipped = NSRect::new(
            NSPoint::new(
                scaled.origin.x,
                host_h - scaled.origin.y - scaled.size.height,
            ),
            scaled.size,
        );
        let _: () = msg_send![control, setFrame: flipped];
    }
    let _: () = msg_send![parent, addSubview: control];
}

/// Clear the update controls inside the host view (the host itself stays owned by the About page).
unsafe fn clear_host_subviews(host: *mut AnyObject) {
    if host.is_null() {
        return;
    }
    loop {
        let subviews: *mut AnyObject = msg_send![host, subviews];
        let count: usize = if subviews.is_null() {
            0
        } else {
            msg_send![subviews, count]
        };
        if count == 0 {
            break;
        }
        let child: *mut AnyObject = msg_send![subviews, objectAtIndex: 0usize];
        let _: () = msg_send![child, removeFromSuperview];
        // `objectAtIndex:` returns an autoreleased (+0) object owned by the `subviews` array,
        // which is itself autoreleased and still retains it; releasing here would double-free.
    }
}

/// Whether tearing the prompt down must close a window of its own. Pure, so the pairing with the focus
/// target is testable: a prompt rendered standalone is closed through its own window **even while a host view
/// is registered** (the settings warm-up registers one), which is exactly what the old `host_view != 0`
/// criterion skipped, leaking the window and its views.
fn teardown_closes_standalone(prompt_inline: bool, window: usize) -> bool {
    !prompt_inline && window != 0
}

unsafe fn close_custom_update_window() {
    let check_button = UPDATE_UI_STATE.lock().unwrap().check_button as *mut AnyObject;
    stop_check_loading_indicator(check_button);
    let mut ui = UPDATE_UI_STATE.lock().unwrap();
    if teardown_closes_standalone(ui.prompt_inline, ui.window) {
        let window = ui.window as *mut AnyObject;
        // Remove subviews before releasing their alloc ownership to avoid AppKit over-release.
        let content: *mut AnyObject = msg_send![window, contentView];
        if !content.is_null() {
            clear_host_subviews(content);
        }
        let _: () = msg_send![window, orderOut: std::ptr::null_mut::<AnyObject>()];
        let _: () = msg_send![window, close];
        release_obj(window);
    } else if ui.host_view != 0 {
        // Inline mode: clear the host's controls, leave the settings window untouched.
        clear_host_subviews(ui.host_view as *mut AnyObject);
    }
    ui.window = 0;
    ui.prompt_inline = false;
    release_block(ui.cancellation);
    ui.cancellation = 0;
    release_block(ui.acknowledgement);
    ui.acknowledgement = 0;
    release_block(ui.update_reply);
    ui.update_reply = 0;
    ui.information_url.clear();
    release_block(ui.permission_reply);
    ui.permission_reply = 0;
    release_block(ui.retry_termination);
    ui.retry_termination = 0;
    ui.waiting_for_quit = false;
    ui.progress = 0;
    ui.status_label = 0;
    ui.cancel_button = 0;
    ui.check_loading_timer = 0;
    ui.check_loading_frame = 0;
    ui.expected_length = 0;
    ui.received_length = 0;
}

/// Register the About page's host view and check-updates button so update steps render inline and
/// the button can report its state (checking / up to date).
pub(crate) fn set_update_host(
    host: *mut AnyObject,
    window: *mut AnyObject,
    check_button: *mut AnyObject,
) {
    let mut ui = UPDATE_UI_STATE.lock().unwrap();
    ui.host_view = host as usize;
    ui.host_window = window as usize;
    ui.check_button = check_button as usize;
}

/// Clear the update host and check-button references; called before the settings window is
/// destroyed so the updater never writes to a deallocated view.
pub(crate) fn clear_update_host() {
    unsafe { close_custom_update_window() };
    let mut ui = UPDATE_UI_STATE.lock().unwrap();
    ui.host_view = 0;
    ui.host_window = 0;
    ui.check_button = 0;
    ui.check_loading_timer = 0;
    ui.check_loading_frame = 0;
}

pub(crate) fn wait_for_quit_active() -> bool {
    UPDATE_UI_STATE.lock().unwrap().waiting_for_quit
}

/// Stop the Braille glyph animation on the check-updates button.
unsafe fn stop_check_loading_indicator(button: *mut AnyObject) {
    if button.is_null() {
        return;
    }
    let timer = {
        let mut ui = UPDATE_UI_STATE.lock().unwrap();
        ui.check_loading_frame = 0;
        std::mem::take(&mut ui.check_loading_timer)
    };
    if timer != 0 {
        let _: () = msg_send![timer as *mut AnyObject, invalidate];
    }
}

fn check_loading_title(frame: usize, label: &str) -> String {
    format!(
        "{} {label}",
        CHECK_LOADING_FRAMES[frame % CHECK_LOADING_FRAMES.len()]
    )
}

unsafe fn set_check_loading_frame(button: *mut AnyObject, frame: usize) {
    if button.is_null() {
        return;
    }
    let title = make_nsstring(&check_loading_title(frame, &t("settings.update_checking")));
    let _: () = msg_send![button, setTitle: title];
    crate::ffi::CFRelease(title as *const c_void);

    // Braille and CJK resolve to different fonts. Preserve the button-generated attributes, then
    // give only the first glyph a slightly larger monospaced font and a 1pt upward optical shift.
    let attributed: *mut AnyObject = msg_send![button, attributedTitle];
    if attributed.is_null() {
        return;
    }
    let adjusted: *mut AnyObject = msg_send![attributed, mutableCopy];
    if adjusted.is_null() {
        return;
    }
    let button_font: *mut AnyObject = msg_send![button, font];
    let button_font_size: f64 = if button_font.is_null() {
        13.0
    } else {
        msg_send![button_font, pointSize]
    };
    let loader_font: *mut AnyObject = msg_send![
        class!(NSFont),
        monospacedSystemFontOfSize: button_font_size + 1.0,
        weight: crate::theme::FONT_WEIGHT_REGULAR
    ];
    let baseline_offset: *mut AnyObject = msg_send![class!(NSNumber), numberWithDouble: 1.0f64];
    let font_key = make_nsstring("NSFont");
    let baseline_key = make_nsstring("NSBaselineOffset");
    let loader_range = NSRange::new(0, 1);
    let _: () =
        msg_send![adjusted, addAttribute: font_key, value: loader_font, range: loader_range];
    let _: () = msg_send![adjusted, addAttribute: baseline_key, value: baseline_offset, range: loader_range];
    crate::ffi::CFRelease(font_key as *const c_void);
    crate::ffi::CFRelease(baseline_key as *const c_void);
    let _: () = msg_send![button, setAttributedTitle: adjusted];
    release_obj(adjusted);
}

extern "C" fn advance_check_loading_frame(_this: *mut c_void, _cmd: Sel, _timer: *mut c_void) {
    callback_guard::void("advance_check_loading_frame", || {
        let mut ui = UPDATE_UI_STATE.lock().unwrap();
        if ui.check_loading_timer == 0 || ui.check_button == 0 {
            return;
        }
        let frame = ui.check_loading_frame;
        ui.check_loading_frame = (frame + 1) % CHECK_LOADING_FRAMES.len();
        let (button, frame) = (ui.check_button as *mut AnyObject, frame);
        drop(ui);
        unsafe { set_check_loading_frame(button, frame) };
    });
}

/// NSTimer target used to cycle the button's Braille glyph on the main run loop.
unsafe fn check_loading_timer_target() -> *mut AnyObject {
    CHECK_LOADING_TIMER_TARGET
        .get_or_init(|| {
            // The class is built once even if a second check starts: register_once owns the slot, so
            // a re-entry reuses the class instead of meeting a duplicate name.
            static CLASS: OnceLock<crate::ffi::StaticClass> = OnceLock::new();
            let cls = crate::ffi::StaticClass::register_once(
                &CLASS,
                c"OhMyTabUpdateCheckLoadingTimerTarget",
                || {
                    let name = c"OhMyTabUpdateCheckLoadingTimerTarget";
                    let superclass = class!(NSObject) as *const _ as *mut AnyObject;
                    let cls = objc_allocateClassPair(superclass, name.as_ptr(), 0);
                    assert!(
                        !cls.is_null(),
                        "dynamic class {} could not be allocated; is it registered twice?",
                        name.to_string_lossy()
                    );
                    let types = CString::new("v@:@").unwrap();
                    class_addMethod(
                        cls,
                        sel!(advanceCheckLoadingFrame:),
                        advance_check_loading_frame as *mut c_void,
                        types.as_ptr(),
                    );
                    let timeout_types = CString::new("v@:").unwrap();
                    class_addMethod(
                        cls,
                        sel!(handleUpdateCheckTimeout),
                        handle_update_check_timeout as *mut c_void,
                        timeout_types.as_ptr(),
                    );
                    objc_registerClassPair(cls);
                    crate::ffi::StaticClass::defining(cls)
                },
            );
            let target: *mut AnyObject = msg_send![cls.0 as *mut AnyObject, new];
            CallbackTarget::new(target)
        })
        .0
}

/// Start the ASCII Braille animation centered together with the localized status label.
unsafe fn start_check_loading_indicator(button: *mut AnyObject) {
    if button.is_null() {
        return;
    }
    stop_check_loading_indicator(button);
    set_check_loading_frame(button, 0);
    let accessibility_label = make_nsstring(&t("settings.update_checking"));
    let _: () = msg_send![button, setAccessibilityLabel: accessibility_label];
    crate::ffi::CFRelease(accessibility_label as *const c_void);

    if crate::theme::reduce_motion_enabled() {
        return;
    }
    let cycle_seconds = CHECK_LOADING_CYCLE_SECONDS;
    let interval = cycle_seconds / CHECK_LOADING_FRAMES.len() as f64;
    UPDATE_UI_STATE.lock().unwrap().check_loading_frame = 1;
    let timer: *mut AnyObject = msg_send![
        class!(NSTimer),
        scheduledTimerWithTimeInterval: interval,
        target: check_loading_timer_target(),
        selector: sel!(advanceCheckLoadingFrame:),
        userInfo: std::ptr::null::<AnyObject>(),
        repeats: true
    ];
    let _: () = msg_send![timer, setTolerance: interval * 0.15];
    UPDATE_UI_STATE.lock().unwrap().check_loading_timer = timer as usize;
}

/// Update the About page check-updates button title and enabled state.
pub(crate) fn set_check_button_status(title: &str, enabled: bool) {
    let button = UPDATE_UI_STATE.lock().unwrap().check_button;
    if button == 0 {
        return;
    }
    unsafe {
        let btn = button as *mut AnyObject;
        if enabled {
            stop_check_loading_indicator(btn);
        }
        let ns = make_nsstring(title);
        let _: () = msg_send![btn, setTitle: ns];
        let _: () = msg_send![btn, setAccessibilityLabel: ns];
        crate::ffi::CFRelease(ns as *const c_void);
        let _: () = msg_send![btn, setEnabled: enabled];
    }
}

/// Restore the About check button to its default "Check for Updates…" title and enabled state.
fn reset_check_button() {
    clear_inline_check();
    set_check_button_status(&t("settings.btn_check_for_updates"), true);
}

/// Enter the inline checking phase: set the button to that label and disable it, record the start
/// time, and arm a timeout guard thread so the button cannot get stuck if Sparkle is silent.
pub(crate) fn begin_inline_check() {
    // No inline check button means there is nothing to guard.
    if UPDATE_UI_STATE.lock().unwrap().check_button == 0 {
        return;
    }

    // Arm the guard before touching AppKit so a stuck UI update cannot prevent the fallback from
    // ever being scheduled.
    *CHECK_TIMER.lock().unwrap() = Some(Instant::now());
    let timeout_target = unsafe { check_loading_timer_target() } as usize;
    std::thread::spawn(move || {
        std::thread::sleep(CHECK_TIMEOUT);
        let stale = {
            let timer = CHECK_TIMER.lock().unwrap();
            match *timer {
                Some(start) => start.elapsed() >= CHECK_TIMEOUT,
                None => false,
            }
        };
        if stale {
            log_info!(
                "Sparkle update check timed out after {}s; scheduling main-thread recovery",
                CHECK_TIMEOUT.as_secs()
            );
            unsafe {
                let target = timeout_target as *mut AnyObject;
                if !target.is_null() {
                    let _: () = msg_send![
                        target,
                        performSelectorOnMainThread: sel!(handleUpdateCheckTimeout),
                        withObject: std::ptr::null::<AnyObject>(),
                        waitUntilDone: false
                    ];
                }
            }
        }
    });

    set_check_button_status(&t("settings.update_checking"), false);
    let check_button = UPDATE_UI_STATE.lock().unwrap().check_button as *mut AnyObject;
    unsafe {
        // End the previous statement so the MutexGuard is released before entering the animator.
        start_check_loading_indicator(check_button)
    };
}

/// Recover the inline check on the main thread after Sparkle stays silent.
extern "C" fn handle_update_check_timeout(_this: *mut c_void, _cmd: Sel) {
    callback_guard::void("handle_update_check_timeout", || {
        if CHECK_TIMER.lock().unwrap().is_none() {
            return;
        }
        clear_inline_check();
        set_check_button_status(&t("settings.btn_retry_update_check"), true);
    });
}

/// Clear the inline checking timer to mark that a result has arrived.
fn clear_inline_check() {
    *CHECK_TIMER.lock().unwrap() = None;
}

unsafe fn make_custom_update_window(driver: *mut c_void, cancellation: *mut c_void) {
    close_custom_update_window();

    let target = render_target(190.0);
    let window_w = 520.0;
    let (content, window) = if target.host.is_null() {
        let window_frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(window_w, 190.0));
        // NSWindowStyleMaskTitled = 1; NSBackingStoreBuffered = 2.
        let window: *mut AnyObject = msg_send![class!(NSWindow), alloc];
        let window: *mut AnyObject = msg_send![
            window,
            initWithContentRect: window_frame,
            styleMask: 1u64,
            backing: 2u64,
            defer: false
        ];
        if window.is_null() {
            return;
        }
        let title = make_nsstring(&t("settings.update_window_title"));
        let _: () = msg_send![window, setTitle: title];
        crate::ffi::CFRelease(title as *const c_void);
        let _: () = msg_send![window, setReleasedWhenClosed: false];
        (msg_send![window, contentView], window)
    } else {
        (target.parent, std::ptr::null_mut())
    };
    let checking_text = t("settings.update_checking");
    let label_frame = prompt_heading_frame(
        window_w,
        118.0,
        &checking_text,
        crate::theme::FONT_SIDEBAR_TITLE,
    );
    let label = prompt_heading_field(
        &checking_text,
        label_frame,
        crate::theme::FONT_SIDEBAR_TITLE,
        crate::theme::FONT_WEIGHT_BOLD,
    );
    add_control(target, window_w, label, label_frame, content);
    // prompt_heading_field returns alloc/init +1; the superview retains it, so balance here.
    release_obj(label);

    let progress: *mut AnyObject = msg_send![class!(NSProgressIndicator), alloc];
    let progress: *mut AnyObject = msg_send![
        progress,
        initWithFrame: NSRect::new(NSPoint::new(32.0, 78.0), NSSize::new(456.0, 16.0))
    ];
    let _: () = msg_send![progress, setIndeterminate: true];
    let _: () = msg_send![progress, startAnimation: std::ptr::null_mut::<AnyObject>()];
    add_control(
        target,
        window_w,
        progress,
        NSRect::new(NSPoint::new(32.0, 78.0), NSSize::new(456.0, 16.0)),
        content,
    );

    let cancel: *mut AnyObject = msg_send![class!(NSButton), alloc];
    let cancel: *mut AnyObject = msg_send![
        cancel,
        initWithFrame: NSRect::new(NSPoint::new(350.0, 24.0), NSSize::new(138.0, 34.0))
    ];
    let cancel_title = make_nsstring(&t("settings.btn_cancel"));
    let _: () = msg_send![cancel, setTitle: cancel_title];
    crate::ffi::CFRelease(cancel_title as *const c_void);
    let _: () = msg_send![cancel, setBezelStyle: 1u64];
    let _: () = msg_send![cancel, setTarget: driver as *mut AnyObject];
    let _: () = msg_send![cancel, setAction: sel!(cancelCustomUpdateCheck:)];
    add_control(
        target,
        window_w,
        cancel,
        NSRect::new(NSPoint::new(350.0, 24.0), NSSize::new(138.0, 34.0)),
        content,
    );

    if !window.is_null() {
        let _: () = msg_send![window, center];
        let _: () = msg_send![window, makeKeyAndOrderFront: std::ptr::null_mut::<AnyObject>()];
    }

    let copied_cancellation = copy_block(cancellation) as usize;
    let mut ui = UPDATE_UI_STATE.lock().unwrap();
    // Inline: window is null so ui.window stays 0 (the host is tracked via host_view); focus and
    // title use host_window.
    ui.window = window as usize;
    ui.cancellation = copied_cancellation;
}

unsafe fn make_custom_result_window(
    driver: *mut c_void,
    acknowledgement: *mut c_void,
    title_text: &str,
    message_text: &str,
) {
    close_custom_update_window();

    let target = render_target(250.0);
    let window_w = 520.0;
    let (content, window) = if target.host.is_null() {
        let window_frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(window_w, 250.0));
        // NSWindowStyleMaskTitled = 1; NSBackingStoreBuffered = 2.
        let window: *mut AnyObject = msg_send![class!(NSWindow), alloc];
        let window: *mut AnyObject = msg_send![
            window,
            initWithContentRect: window_frame,
            styleMask: 1u64,
            backing: 2u64,
            defer: false
        ];
        if window.is_null() {
            return;
        }
        let window_title = make_nsstring(&t("settings.update_window_title"));
        let _: () = msg_send![window, setTitle: window_title];
        crate::ffi::CFRelease(window_title as *const c_void);
        let _: () = msg_send![window, setReleasedWhenClosed: false];
        (msg_send![window, contentView], window)
    } else {
        (target.parent, std::ptr::null_mut())
    };
    let title_frame =
        prompt_heading_frame(window_w, 164.0, title_text, crate::theme::FONT_PAGE_TITLE);
    let title = prompt_heading_field(
        title_text,
        title_frame,
        crate::theme::FONT_PAGE_TITLE,
        crate::theme::FONT_WEIGHT_BOLD,
    );
    add_control(target, window_w, title, title_frame, content);
    // prompt_heading_field returns alloc/init +1; the superview retains it, so balance here.
    release_obj(title);

    let message: *mut AnyObject = msg_send![class!(NSTextField), alloc];
    let message: *mut AnyObject = msg_send![
        message,
        initWithFrame: NSRect::new(NSPoint::new(32.0, 106.0), NSSize::new(456.0, 44.0))
    ];
    let message_ns = make_nsstring(message_text);
    let _: () = msg_send![message, setStringValue: message_ns];
    crate::ffi::CFRelease(message_ns as *const c_void);
    let _: () = msg_send![message, setBezeled: false];
    let _: () = msg_send![message, setDrawsBackground: false];
    let _: () = msg_send![message, setEditable: false];
    let _: () = msg_send![message, setSelectable: false];
    let message_font: *mut AnyObject =
        msg_send![class!(NSFont), systemFontOfSize: crate::theme::FONT_CONTROL];
    let _: () = msg_send![message, setFont: message_font];
    let _: () = msg_send![message, setLineBreakMode: 0u64];
    let _: () = msg_send![message, setMaximumNumberOfLines: 0isize];
    add_control(
        target,
        window_w,
        message,
        NSRect::new(NSPoint::new(32.0, 106.0), NSSize::new(456.0, 44.0)),
        content,
    );

    let ok = crate::settings::components::SettingsButton::action(
        NSRect::new(NSPoint::new(350.0, 24.0), NSSize::new(138.0, 34.0)),
        &t("alert.btn_ok"),
        driver as *mut AnyObject,
        sel!(acknowledgeCustomUpdateResult:),
        crate::settings::components::SettingsButtonRole::Action,
    );
    add_control(
        target,
        window_w,
        ok,
        NSRect::new(NSPoint::new(350.0, 24.0), NSSize::new(138.0, 34.0)),
        content,
    );
    crate::settings::widgets::refresh_settings_button_tracking(ok);

    if !window.is_null() {
        let _: () = msg_send![window, center];
        let _: () = msg_send![window, makeKeyAndOrderFront: std::ptr::null_mut::<AnyObject>()];
    }

    let copied_acknowledgement = copy_block(acknowledgement) as usize;
    let mut ui = UPDATE_UI_STATE.lock().unwrap();
    ui.window = window as usize;
    ui.acknowledgement = copied_acknowledgement;
}

/// Build the first-run update permission window without Sparkle's standard icon-bearing UI.
unsafe fn make_custom_permission_window(driver: *mut c_void, reply: *mut c_void) {
    close_custom_update_window();
    let target = render_target(240.0);
    let window_w = 560.0;
    let (content, window) = if target.host.is_null() {
        let window_frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(window_w, 240.0));
        let window: *mut AnyObject = msg_send![class!(NSWindow), alloc];
        let window: *mut AnyObject = msg_send![
            window,
            initWithContentRect: window_frame,
            styleMask: 1u64,
            backing: 2u64,
            defer: false
        ];
        if window.is_null() {
            return;
        }
        let window_title = make_nsstring(&t("settings.update_window_title"));
        let _: () = msg_send![window, setTitle: window_title];
        crate::ffi::CFRelease(window_title as *const c_void);
        let _: () = msg_send![window, setReleasedWhenClosed: false];
        (msg_send![window, contentView], window)
    } else {
        (target.parent, std::ptr::null_mut())
    };
    let app = app_display_name();

    let permission_text = t("settings.update_permission_title");
    let title_frame = prompt_heading_frame(
        window_w,
        172.0,
        &permission_text,
        crate::theme::FONT_SIDEBAR_TITLE,
    );
    let title = prompt_heading_field(
        &permission_text,
        title_frame,
        crate::theme::FONT_SIDEBAR_TITLE,
        crate::theme::FONT_WEIGHT_BOLD,
    );
    add_control(target, window_w, title, title_frame, content);
    // prompt_heading_field returns alloc/init +1; the superview retains it, so balance here.
    release_obj(title);

    let message: *mut AnyObject = msg_send![class!(NSTextField), alloc];
    let message: *mut AnyObject = msg_send![
        message,
        initWithFrame: NSRect::new(NSPoint::new(32.0, 112.0), NSSize::new(496.0, 44.0))
    ];
    let permission_message = tf("settings.update_permission_message", &[("app", &app)]);
    set_string_value(message, &permission_message);
    let _: () = msg_send![message, setBezeled: false];
    let _: () = msg_send![message, setDrawsBackground: false];
    let _: () = msg_send![message, setEditable: false];
    let _: () = msg_send![message, setSelectable: false];
    let message_font: *mut AnyObject =
        msg_send![class!(NSFont), systemFontOfSize: crate::theme::FONT_CONTROL];
    let _: () = msg_send![message, setFont: message_font];
    let _: () = msg_send![message, setLineBreakMode: 0u64];
    let _: () = msg_send![message, setMaximumNumberOfLines: 0isize];
    add_control(
        target,
        window_w,
        message,
        NSRect::new(NSPoint::new(32.0, 112.0), NSSize::new(496.0, 44.0)),
        content,
    );

    let later: *mut AnyObject = msg_send![class!(NSButton), alloc];
    let later: *mut AnyObject = msg_send![
        later,
        initWithFrame: NSRect::new(NSPoint::new(32.0, 28.0), NSSize::new(180.0, 36.0))
    ];
    let later_title = make_nsstring(&t("settings.btn_not_now"));
    let _: () = msg_send![later, setTitle: later_title];
    crate::ffi::CFRelease(later_title as *const c_void);
    let _: () = msg_send![later, setBezelStyle: 1u64];
    let _: () = msg_send![later, setTarget: driver as *mut AnyObject];
    let _: () = msg_send![later, setAction: sel!(deferAutomaticUpdate:)];
    add_control(
        target,
        window_w,
        later,
        NSRect::new(NSPoint::new(32.0, 28.0), NSSize::new(180.0, 36.0)),
        content,
    );

    let enable: *mut AnyObject = msg_send![class!(NSButton), alloc];
    let enable: *mut AnyObject = msg_send![
        enable,
        initWithFrame: NSRect::new(NSPoint::new(348.0, 28.0), NSSize::new(180.0, 36.0))
    ];
    let enable_title = make_nsstring(&t("settings.btn_enable_auto_check"));
    let _: () = msg_send![enable, setTitle: enable_title];
    crate::ffi::CFRelease(enable_title as *const c_void);
    let _: () = msg_send![enable, setBezelStyle: 1u64];
    let _: () = msg_send![enable, setTarget: driver as *mut AnyObject];
    let _: () = msg_send![enable, setAction: sel!(allowAutomaticUpdate:)];
    add_control(
        target,
        window_w,
        enable,
        NSRect::new(NSPoint::new(348.0, 28.0), NSSize::new(180.0, 36.0)),
        content,
    );

    let copied_reply = copy_block(reply) as usize;
    let mut ui = UPDATE_UI_STATE.lock().unwrap();
    ui.window = window as usize;
    ui.permission_reply = copied_reply;

    if !window.is_null() {
        let _: () = msg_send![window, center];
        let _: () = msg_send![window, makeKeyAndOrderFront: std::ptr::null_mut::<AnyObject>()];
    }
}

unsafe fn answer_update_permission(enabled: bool) {
    let reply = {
        let mut ui = UPDATE_UI_STATE.lock().unwrap();
        let reply = ui.permission_reply;
        ui.permission_reply = 0;
        reply
    };
    close_custom_update_window();

    let response_class = AnyClass::get(c"SUUpdatePermissionResponse")
        .expect("Sparkle update permission response class is loaded");
    let response_allocated = send_id(response_class as *const _ as *mut AnyObject, sel!(alloc));
    type Fn = unsafe extern "C" fn(*mut AnyObject, Sel, bool, bool) -> *mut AnyObject;
    let f: Fn = std::mem::transmute(objc_msgSend as *const ());
    let response = f(
        response_allocated,
        sel!(initWithAutomaticUpdateChecks:sendSystemProfile:),
        enabled,
        false,
    );
    invoke_object_reply(reply, response as *mut c_void);
    release_obj(response);
    release_block(reply);
}

extern "C" fn show_update_permission(
    this: *mut c_void,
    _cmd: Sel,
    _request: *mut c_void,
    reply: *mut c_void,
) {
    callback_guard::void("show_update_permission", || {
        unsafe { make_custom_permission_window(this, reply) };
    });
}

extern "C" fn allow_automatic_update(_this: *mut c_void, _cmd: Sel, _sender: *mut c_void) {
    callback_guard::void("allow_automatic_update", || {
        unsafe { answer_update_permission(true) };
    });
}

extern "C" fn defer_automatic_update(_this: *mut c_void, _cmd: Sel, _sender: *mut c_void) {
    callback_guard::void("defer_automatic_update", || {
        unsafe { answer_update_permission(false) };
    });
}

/// Build the custom update window's release-notes view from Sparkle's appcast item description.
fn release_notes_heading_style(level: u8) -> (f64, f64) {
    if level == 1 {
        (
            crate::theme::FONT_SIDEBAR_TITLE,
            crate::theme::FONT_WEIGHT_BOLD,
        )
    } else {
        (
            crate::theme::FONT_CONTROL,
            crate::theme::FONT_WEIGHT_SEMIBOLD,
        )
    }
}

unsafe fn make_release_notes_view(
    item: *mut AnyObject,
    measured_width: ReleaseNotesMeasuredWidth,
) -> Option<(*mut AnyObject, f64)> {
    // The frame `add_control` receives stays at `RELEASE_NOTES_LAYOUT_WIDTH` and is scaled by the
    // same host/window factor, so building at this measured width keeps the document and its clip
    // view the same size instead of depending on a display-time reflow.
    let width = measured_width.points();
    if item.is_null() {
        return None;
    }

    let description: *mut AnyObject = msg_send![item, itemDescription];
    let description = nsstring_to_string(description);
    let description = select_release_notes_locale(&description, &crate::i18n::current_locale());
    if description.trim().is_empty() {
        return None;
    }

    let format: *mut AnyObject = msg_send![item, itemDescriptionFormat];
    let format = nsstring_to_string(format);
    let document = if format.eq_ignore_ascii_case("markdown") {
        render_release_notes_markdown(&description)
    } else {
        ReleaseNotesDocument {
            text: description,
            heading_ranges: Vec::new(),
        }
    };
    if document.text.trim().is_empty() {
        return None;
    }

    let source = make_nsstring(&document.text);
    let attributed: *mut AnyObject = msg_send![class!(NSMutableAttributedString), alloc];
    let attributed: *mut AnyObject = msg_send![attributed, initWithString: source];
    crate::ffi::CFRelease(source as *const c_void);
    if attributed.is_null() {
        return None;
    }

    let length: usize = msg_send![attributed, length];
    if length > 0 {
        let font: *mut AnyObject =
            msg_send![class!(NSFont), systemFontOfSize: crate::theme::FONT_CONTROL];
        let color: *mut AnyObject = msg_send![class!(NSColor), labelColor];
        let font_key = make_nsstring("NSFont");
        let color_key = make_nsstring("NSForegroundColor");
        let paragraph_key = make_nsstring("NSParagraphStyle");
        let body_style: *mut AnyObject = msg_send![class!(NSMutableParagraphStyle), alloc];
        let body_style: *mut AnyObject = msg_send![body_style, init];
        let body_line_height = crate::theme::line_height(
            crate::theme::FONT_CONTROL,
            crate::theme::LINE_HEIGHT_BODY_RATIO,
        );
        let _: () = msg_send![body_style, setMinimumLineHeight: body_line_height];
        let _: () = msg_send![body_style, setMaximumLineHeight: body_line_height];
        let _: () = msg_send![
            attributed,
            addAttribute: font_key,
            value: font,
            range: NSRange::new(0, length)
        ];
        let _: () = msg_send![
            attributed,
            addAttribute: color_key,
            value: color,
            range: NSRange::new(0, length)
        ];
        let _: () = msg_send![
            attributed,
            addAttribute: paragraph_key,
            value: body_style,
            range: NSRange::new(0, length)
        ];
        release_obj(body_style);
        for heading in &document.heading_ranges {
            let (size, weight) = release_notes_heading_style(heading.level);
            let heading_font: *mut AnyObject = msg_send![
                class!(NSFont),
                systemFontOfSize: size,
                weight: weight
            ];
            let _: () = msg_send![
                attributed,
                addAttribute: font_key,
                value: heading_font,
                range: heading.range
            ];
            let heading_style: *mut AnyObject = msg_send![class!(NSMutableParagraphStyle), alloc];
            let heading_style: *mut AnyObject = msg_send![heading_style, init];
            let line_height =
                crate::theme::line_height(size, crate::theme::LINE_HEIGHT_TITLE_RATIO);
            let _: () = msg_send![heading_style, setMinimumLineHeight: line_height];
            let _: () = msg_send![heading_style, setMaximumLineHeight: line_height];
            let _: () = msg_send![
                attributed,
                addAttribute: paragraph_key,
                value: heading_style,
                range: heading.range
            ];
            release_obj(heading_style);
        }
        crate::ffi::CFRelease(font_key as *const c_void);
        crate::ffi::CFRelease(color_key as *const c_void);
        crate::ffi::CFRelease(paragraph_key as *const c_void);
    }

    let text_view: *mut AnyObject = msg_send![class!(NSTextView), alloc];
    let text_view: *mut AnyObject = msg_send![
        text_view,
        initWithFrame: NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(width, 1.0))
    ];
    if text_view.is_null() {
        release_obj(attributed);
        return None;
    }
    let _: () = msg_send![text_view, setEditable: false];
    let _: () = msg_send![text_view, setSelectable: true];
    let _: () = msg_send![text_view, setDrawsBackground: false];
    let _: () = msg_send![text_view, setTextContainerInset: NSSize::new(0.0, 0.0)];
    let text_container: *mut AnyObject = msg_send![text_view, textContainer];
    let _: () = msg_send![text_container, setLineFragmentPadding: 0.0f64];
    let _: () = msg_send![text_container, setWidthTracksTextView: true];
    let _: () = msg_send![text_container, setContainerSize: NSSize::new(width, 1_000_000.0)];
    let _: () = msg_send![text_view, setHorizontallyResizable: false];
    let _: () = msg_send![text_view, setVerticallyResizable: true];
    // NSTextView receives rich text through its text storage; it has no setAttributedString:
    // selector of its own.
    let text_storage: *mut AnyObject = msg_send![text_view, textStorage];
    let _: () = msg_send![text_storage, setAttributedString: attributed];
    release_obj(attributed);

    let layout: *mut AnyObject = msg_send![text_view, layoutManager];
    let _: () = msg_send![layout, ensureLayoutForTextContainer: text_container];
    let used: NSRect = msg_send![layout, usedRectForTextContainer: text_container];
    let content_height = (used.size.height.ceil() + 4.0).max(24.0);
    let visible_height = content_height.min(UPDATE_RELEASE_NOTES_MAX_HEIGHT);

    let scroll: *mut AnyObject = msg_send![class!(NSScrollView), alloc];
    let scroll: *mut AnyObject = msg_send![
        scroll,
        initWithFrame: NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(width, visible_height))
    ];
    if scroll.is_null() {
        release_obj(text_view);
        return None;
    }
    let _: () = msg_send![scroll, setBorderType: 0u64];
    let _: () = msg_send![scroll, setDrawsBackground: false];
    let _: () = msg_send![scroll, setHasHorizontalScroller: false];
    let _: () = msg_send![scroll, setHasVerticalScroller: content_height > visible_height];
    let _: () = msg_send![scroll, setAutohidesScrollers: true];
    let _: () = msg_send![scroll, setScrollerStyle: 1isize];
    let _: () = msg_send![text_view, setFrameSize: NSSize::new(width, content_height)];
    let _: () = msg_send![text_view, setVerticallyResizable: false];
    let _: () = msg_send![scroll, setDocumentView: text_view];
    release_obj(text_view);
    Some((scroll, visible_height))
}

struct ReleaseNotesDocument {
    text: String,
    heading_ranges: Vec<ReleaseNotesHeadingRange>,
}

struct ReleaseNotesHeadingRange {
    range: NSRange,
    level: u8,
}

/// Render the block-level Markdown used by release notes with explicit line breaks and styles.
///
/// Foundation's Markdown initializer stores headings and lists as presentation-intent
/// attributes. A plain NSTextView does not consistently lay those attributes out, so the
/// release-note subset is normalized here before it enters TextKit.
fn render_release_notes_markdown(source: &str) -> ReleaseNotesDocument {
    let mut text = String::new();
    let mut heading_ranges = Vec::new();

    for line in source.lines() {
        let (line, heading_level) = markdown_heading(line);
        let (line, is_list) = markdown_list_item(line);
        let line = if is_list {
            format!("• {line}")
        } else {
            line.to_string()
        };
        let start = text.encode_utf16().count();
        text.push_str(&line);
        let length = line.encode_utf16().count();
        if let Some(level) = heading_level {
            heading_ranges.push(ReleaseNotesHeadingRange {
                range: NSRange::new(start, length),
                level,
            });
        }
        text.push('\n');
    }

    ReleaseNotesDocument {
        text,
        heading_ranges,
    }
}

fn markdown_heading(line: &str) -> (&str, Option<u8>) {
    let hash_count = line.chars().take_while(|ch| *ch == '#').count();
    if !(1..=6).contains(&hash_count) {
        return (line, None);
    }
    let Some(rest) = line.get(hash_count..) else {
        return (line, None);
    };
    if !rest.starts_with(char::is_whitespace) {
        return (line, None);
    }
    (rest.trim_start(), Some(hash_count as u8))
}

fn markdown_list_item(line: &str) -> (&str, bool) {
    if let Some(rest) = line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")) {
        (rest, true)
    } else {
        (line, false)
    }
}

/// Select one locale section from a combined release-notes Markdown document.
///
/// Sections use HTML comments so the complete document can be embedded in Sparkle's single
/// `<description>` element without adding visible marker text to the rendered Markdown:
/// `<!-- locale: zh-Hans -->` ... `<!-- /locale -->`.
fn select_release_notes_locale(source: &str, locale: &str) -> String {
    let mut sections: Vec<(String, String)> = Vec::new();
    let mut active: Option<(String, String)> = None;

    for line in source.lines() {
        let trimmed = line.trim();
        if let Some(tag) = trimmed.strip_prefix("<!-- locale:").and_then(|rest| {
            rest.strip_suffix("-->")
                .map(str::trim)
                .filter(|tag| !tag.is_empty())
        }) {
            if let Some(section) = active.take() {
                sections.push(section);
            }
            active = Some((tag.to_string(), String::new()));
            continue;
        }
        if trimmed == RELEASE_NOTES_LOCALE_END {
            if let Some(section) = active.take() {
                sections.push(section);
            }
            continue;
        }
        if let Some((_, content)) = active.as_mut() {
            content.push_str(line);
            content.push('\n');
        }
    }
    if let Some(section) = active {
        sections.push(section);
    }

    // A legacy single-language document remains valid and is displayed as-is.
    if sections.is_empty() {
        return source.to_string();
    }

    let locale_matches = |tag: &str, wanted: &str| {
        tag.eq_ignore_ascii_case(wanted) || (wanted == "zh-Hans" && tag.eq_ignore_ascii_case("zh"))
    };
    sections
        .iter()
        .find(|(tag, _)| locale_matches(tag, locale))
        .or_else(|| sections.iter().find(|(tag, _)| locale_matches(tag, "en")))
        .or_else(|| sections.first())
        .map(|(_, content)| content.trim().to_string())
        .unwrap_or_default()
}

/// Build the update-available prompt without using Sparkle's standard alert.
unsafe fn make_custom_update_found_window(
    driver: *mut c_void,
    item: *mut c_void,
    stage: isize,
    information_only: bool,
    reply: *mut c_void,
) {
    close_custom_update_window();

    let app = app_display_name();
    let item = item as *mut AnyObject;
    let version = if item.is_null() {
        "0.0.0".to_string()
    } else {
        let display = nsstring_to_string(msg_send![item, displayVersionString]);
        if display.is_empty() {
            nsstring_to_string(msg_send![item, versionString])
        } else {
            display
        }
    };
    let version = if version.is_empty() {
        "?".to_string()
    } else {
        version
    };
    let prompt_kind = update_prompt_kind(stage, information_only);
    {
        let mut state = UPDATE_UI_STATE.lock().unwrap();
        state.prompt_kind = match prompt_kind {
            UpdatePromptKind::Available => 0,
            UpdatePromptKind::Downloaded => 1,
            UpdatePromptKind::Installing => 2,
            UpdatePromptKind::InformationOnly => 3,
        };
        state.prompt_target_build = update_item_build(item);
    }
    let title_key = match prompt_kind {
        UpdatePromptKind::Available => "settings.update_available_title",
        UpdatePromptKind::Downloaded => "settings.update_downloaded_title",
        UpdatePromptKind::Installing => "settings.update_installing_title",
        UpdatePromptKind::InformationOnly => "settings.update_information_title",
    };
    let title_text = tf(title_key, &[("app", &app)]);
    let message_key = match prompt_kind {
        UpdatePromptKind::Available => "settings.update_available_message",
        UpdatePromptKind::Downloaded => "settings.update_downloaded_message",
        UpdatePromptKind::Installing => "settings.update_installing_message",
        UpdatePromptKind::InformationOnly => "settings.update_information_message",
    };
    let message_text = tf(message_key, &[("app", &app), ("version", &version)]);
    let information_url = if prompt_kind == UpdatePromptKind::InformationOnly && !item.is_null() {
        let url: *mut AnyObject = msg_send![item, infoURL];
        let absolute_string: *mut AnyObject = msg_send![url, absoluteString];
        nsstring_to_string(absolute_string)
    } else {
        String::new()
    };

    let window_w = PROMPT_WINDOW_W;
    let button_y = 14.0;
    let button_gap = 4.0;
    let message_h = 44.0;
    let layout_scale = prompt_layout_scale(window_w);
    let skip_w = if prompt_kind == UpdatePromptKind::InformationOnly {
        180.0 * layout_scale
    } else {
        166.0 * layout_scale
    };
    let later_w = 166.0 * layout_scale;
    let install_w = if prompt_kind == UpdatePromptKind::InformationOnly {
        180.0 * layout_scale
    } else {
        200.0 * layout_scale
    };

    // Measure all actions through the shared settings button helper. The three buttons stay the
    // same height, so a long localized action cannot make only one control look misaligned.
    let skip_title = match prompt_kind {
        UpdatePromptKind::Installing => t("settings.btn_cancel_update_installation"),
        UpdatePromptKind::InformationOnly => t("settings.btn_remind_later"),
        _ => t("settings.btn_skip_version"),
    };
    let skip_action = if prompt_kind == UpdatePromptKind::InformationOnly {
        sel!(dismissCustomUpdate:)
    } else {
        sel!(skipCustomUpdate:)
    };
    let skip = crate::settings::components::SettingsButton::action(
        NSRect::new(NSPoint::new(32.0, button_y), NSSize::new(166.0, 36.0)),
        &skip_title,
        driver as *mut AnyObject,
        skip_action,
        crate::settings::components::SettingsButtonRole::Action,
    );
    let skip_h = crate::settings::widgets::configure_settings_button_wrapping(skip, skip_w, 3);

    let later_title = t("settings.btn_remind_later");
    let later = crate::settings::components::SettingsButton::action(
        NSRect::new(NSPoint::new(220.0, button_y), NSSize::new(166.0, 36.0)),
        &later_title,
        driver as *mut AnyObject,
        sel!(dismissCustomUpdate:),
        crate::settings::components::SettingsButtonRole::Action,
    );
    let later_h = crate::settings::widgets::configure_settings_button_wrapping(later, later_w, 3);
    if prompt_kind == UpdatePromptKind::InformationOnly {
        let _: () = msg_send![later, setHidden: true];
    }

    let install_title = match prompt_kind {
        UpdatePromptKind::Installing => t("settings.btn_install_relaunch"),
        UpdatePromptKind::InformationOnly => t("settings.btn_open_update_info"),
        _ => t("settings.btn_install_update"),
    };
    let install_action = if prompt_kind == UpdatePromptKind::InformationOnly {
        sel!(openInformationUpdate:)
    } else {
        sel!(installCustomUpdate:)
    };
    let install = crate::settings::components::SettingsButton::action(
        NSRect::new(NSPoint::new(408.0, button_y), NSSize::new(200.0, 36.0)),
        &install_title,
        driver as *mut AnyObject,
        install_action,
        crate::settings::components::SettingsButtonRole::Primary,
    );
    if prompt_kind == UpdatePromptKind::InformationOnly
        && !is_safe_update_info_url(&information_url)
    {
        let _: () = msg_send![install, setEnabled: false];
    }
    let key_equivalent = make_nsstring("\r");
    let _: () = msg_send![install, setKeyEquivalent: key_equivalent];
    crate::ffi::CFRelease(key_equivalent as *const c_void);
    let install_h =
        crate::settings::widgets::configure_settings_button_wrapping(install, install_w, 3);

    let button_h = [skip_h, later_h, install_h]
        .into_iter()
        .fold(36.0f64, f64::max);
    // The builder derives the measured width from `layout_scale`; the standalone frame below stays
    // in layout coordinates and `add_control` scales it to that same width.
    let release_notes = make_release_notes_view(item, release_notes_measured_width(layout_scale));
    let release_notes_h = release_notes.map_or(0.0, |(_, height)| height);
    let release_notes_y = button_y + button_h + button_gap;
    let message_y = if release_notes_h > 0.0 {
        release_notes_y + release_notes_h + button_gap
    } else {
        release_notes_y
    };
    let title_y = message_y + message_h + 10.0;
    // The title wraps to as many lines as `FONT_PAGE_TITLE` needs, so its height is what the font
    // measures at the width the label is installed at rather than one line box. Measured before
    // the window exists: the standalone window's height depends on it.
    let (title_box, _, title_h) = prompt_title_box(
        &title_text,
        prompt_title_layout_frame(window_w, 0.0).size.width,
        layout_scale,
    );
    let title_frame = NSRect::new(
        NSPoint::new(title_box.origin.x, title_y),
        NSSize::new(title_box.size.width, title_h),
    );
    let window_h = title_y + title_h + 8.0;
    let target = render_target(window_h);
    let (content, window) = if target.host.is_null() {
        let window_frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(window_w, window_h));
        // NSWindowStyleMaskTitled = 1; NSBackingStoreBuffered = 2.
        let window: *mut AnyObject = msg_send![class!(NSWindow), alloc];
        let window: *mut AnyObject = msg_send![
            window,
            initWithContentRect: window_frame,
            styleMask: 1u64,
            backing: 2u64,
            defer: false
        ];
        if window.is_null() {
            return;
        }
        let window_title = make_nsstring(&t("settings.update_window_title"));
        let _: () = msg_send![window, setTitle: window_title];
        crate::ffi::CFRelease(window_title as *const c_void);
        let _: () = msg_send![window, setReleasedWhenClosed: false];
        (msg_send![window, contentView], window)
    } else {
        (target.parent, std::ptr::null_mut())
    };
    let title: *mut AnyObject = msg_send![class!(NSTextField), alloc];
    let title: *mut AnyObject = msg_send![title, initWithFrame: title_frame];
    let title_ns = make_nsstring(&title_text);
    let _: () = msg_send![title, setStringValue: title_ns];
    crate::ffi::CFRelease(title_ns as *const c_void);
    let _: () = msg_send![title, setBezeled: false];
    let _: () = msg_send![title, setDrawsBackground: false];
    let _: () = msg_send![title, setEditable: false];
    let _: () = msg_send![title, setSelectable: false];
    let _: () = msg_send![title, setAlignment: 1isize]; // centered
    let title_font: *mut AnyObject =
        msg_send![class!(NSFont), boldSystemFontOfSize: crate::theme::FONT_PAGE_TITLE];
    let _: () = msg_send![title, setFont: title_font];
    // Word wrapping, not truncation: a title that does not fit on one line grows to a second
    // line inside the height measured above.
    let _: () = msg_send![title, setUsesSingleLineMode: false];
    let _: () = msg_send![title, setLineBreakMode: 0isize]; // NSLineBreakByWordWrapping
    if msg_send![title, respondsToSelector: sel!(setMaximumNumberOfLines:)] {
        let _: () = msg_send![title, setMaximumNumberOfLines: 0isize];
    }
    add_control(target, window_w, title, title_frame, content);
    // prompt_heading_field returns alloc/init +1; the superview retains it, so balance here.
    release_obj(title);

    let message: *mut AnyObject = msg_send![class!(NSTextField), alloc];
    let message: *mut AnyObject = msg_send![
        message,
        initWithFrame: NSRect::new(NSPoint::new(32.0, message_y), NSSize::new(576.0, message_h))
    ];
    let message_ns = make_nsstring(&message_text);
    let _: () = msg_send![message, setStringValue: message_ns];
    crate::ffi::CFRelease(message_ns as *const c_void);
    let _: () = msg_send![message, setBezeled: false];
    let _: () = msg_send![message, setDrawsBackground: false];
    let _: () = msg_send![message, setEditable: false];
    let _: () = msg_send![message, setSelectable: false];
    let _: () = msg_send![message, setAlignment: 1isize]; // centered
    let message_font: *mut AnyObject =
        msg_send![class!(NSFont), systemFontOfSize: crate::theme::FONT_CONTROL];
    let _: () = msg_send![message, setFont: message_font];
    let _: () = msg_send![message, setLineBreakMode: 0u64];
    let _: () = msg_send![message, setMaximumNumberOfLines: 0isize];
    add_control(
        target,
        window_w,
        message,
        NSRect::new(NSPoint::new(32.0, message_y), NSSize::new(576.0, message_h)),
        content,
    );

    if let Some((release_notes, release_notes_h)) = release_notes {
        let release_notes_frame = NSRect::new(
            NSPoint::new(32.0, release_notes_y),
            NSSize::new(RELEASE_NOTES_LAYOUT_WIDTH, release_notes_h),
        );
        let _: () = msg_send![release_notes, setFrame: release_notes_frame];
        add_control(
            target,
            window_w,
            release_notes,
            release_notes_frame,
            content,
        );
    }

    let (skip_frame, later_frame, install_frame) =
        if prompt_kind == UpdatePromptKind::InformationOnly {
            (
                NSRect::new(NSPoint::new(128.0, button_y), NSSize::new(180.0, button_h)),
                NSRect::new(NSPoint::new(0.0, button_y), NSSize::new(1.0, button_h)),
                NSRect::new(NSPoint::new(332.0, button_y), NSSize::new(180.0, button_h)),
            )
        } else {
            (
                NSRect::new(NSPoint::new(32.0, button_y), NSSize::new(166.0, button_h)),
                NSRect::new(NSPoint::new(220.0, button_y), NSSize::new(166.0, button_h)),
                NSRect::new(NSPoint::new(408.0, button_y), NSSize::new(200.0, button_h)),
            )
        };
    let _: () = msg_send![skip, setFrame: skip_frame];
    add_control(target, window_w, skip, skip_frame, content);
    crate::settings::widgets::center_settings_button_label(skip, button_h);

    let _: () = msg_send![later, setFrame: later_frame];
    add_control(target, window_w, later, later_frame, content);
    crate::settings::widgets::center_settings_button_label(later, button_h);

    let _: () = msg_send![install, setFrame: install_frame];
    add_control(target, window_w, install, install_frame, content);
    crate::settings::widgets::center_settings_button_label(install, button_h);

    if !window.is_null() {
        let _: () = msg_send![window, center];
        let _: () = msg_send![window, makeKeyAndOrderFront: std::ptr::null_mut::<AnyObject>()];
    }

    let copied_reply = copy_block(reply) as usize;
    let mut ui = UPDATE_UI_STATE.lock().unwrap();
    ui.window = window as usize;
    ui.update_reply = copied_reply;
    if let Some(dir) = crate::dev_flags::value("dump-inline-prompt") {
        let host = ui.host_view as *mut AnyObject;
        if !host.is_null() {
            let path = format!("{dir}/inline-{}.png", crate::i18n::current_locale());
            if dump_prompt_view(host, &path) {
                log_info!("[dump-inline-prompt] wrote {path}");
            }
        }
    }
    ui.information_url = information_url;
}

/// Whether `label` shows its whole text inside `frame` at the width `wrap_width`.
///
/// The frame alone is not enough to ask this: an inline prompt installs the title at the host's
/// narrower width while keeping its height, so a check that reads the installed frame measures the
/// already-shrunk box as if it were the authored one. The wrap width is passed in so the caller
/// states the width it is testing. A field that is set to truncate fails outright, because the
/// truncation is the defect this check exists for.
unsafe fn text_field_fits(
    label: *mut AnyObject,
    frame: NSRect,
    wrap_width: f64,
    check_wrap_mode: bool,
) -> bool {
    let text = nsstring_to_string(msg_send![label, stringValue]);
    if text.is_empty() || wrap_width <= 0.0 {
        return true;
    }
    if check_wrap_mode {
        let single_line: bool = msg_send![label, usesSingleLineMode];
        let break_mode: isize = msg_send![label, lineBreakMode];
        // NSLineBreakByWordWrapping is 0; every other mode truncates or clips.
        if single_line || break_mode != 0 {
            log_info!(
                "[smoke-update-prompts] field truncates instead of wrapping: text={:?}, single_line={single_line}, line_break_mode={break_mode}",
                text
            );
            return false;
        }
    }
    let attributed: *mut AnyObject = msg_send![label, attributedStringValue];
    let required = crate::settings::widgets::textkit_line_fragments(attributed, wrap_width)
        .map(|(used, _)| used.size.height)
        .unwrap_or(0.0);
    if !required.is_finite() || required > frame.size.height + 1.0 {
        log_info!(
            "[smoke-update-prompts] text does not fit: text={:?}, required_h={:.1}, wrap_width={wrap_width:.1}, frame={:?}",
            text,
            required,
            frame
        );
        return false;
    }
    true
}

/// Whether the prompt's title and message show their whole text inside the frames they were given.
///
/// The title used to be a single-line field in a 32pt box with a default truncation mode, so a
/// localized title longer than its column was cut off mid-character and nothing reported it. Both
/// fields wrap now; this is what notices when one of them no longer fits.
///
/// `at_layout_width` names the width the prompt was authored at. For a standalone prompt that is
/// the frame itself; for an inline one it is the frame divided by the host/window scale, so the
/// title is judged against the width its text was measured at, not the narrower installed box.
unsafe fn update_prompt_text_labels_fit(
    view: *mut AnyObject,
    at_layout_width: bool,
    window_w: f64,
) -> (bool, usize) {
    if view.is_null() {
        return (true, 0);
    }
    let is_field: bool = msg_send![view, isKindOfClass: class!(NSTextField)];
    let is_button: bool = msg_send![view, isKindOfClass: class!(NSButton)];
    let mut ok = true;
    let mut checked = 0;
    if is_field && !is_button {
        let frame: NSRect = msg_send![view, frame];
        // A field narrower than 2pt belongs to a control the prompt collapsed to hide it (the
        // information-only prompt's "Remind Me Later" sits in a 1pt frame). It is not drawn, and
        // judging it as clipped text reports a defect the user never sees.
        if frame.size.width > 2.0 && !nsstring_to_string(msg_send![view, stringValue]).is_empty() {
            checked += 1;
            let wrap_width = if at_layout_width {
                unscale_installed_width(frame.size.width, prompt_install_scale(window_w))
            } else {
                frame.size.width
            };
            if !text_field_fits(view, frame, wrap_width, at_layout_width) {
                ok = false;
            }
        }
    }
    let subviews: *mut AnyObject = msg_send![view, subviews];
    if !subviews.is_null() {
        let count: usize = msg_send![subviews, count];
        for index in 0..count {
            let child: *mut AnyObject = msg_send![subviews, objectAtIndex: index as isize];
            let (child_ok, child_checked) =
                update_prompt_text_labels_fit(child, at_layout_width, window_w);
            ok = ok && child_ok;
            checked += child_checked;
        }
    }
    (ok, checked)
}

unsafe fn update_prompt_button_labels_fit(view: *mut AnyObject) -> (bool, usize) {
    if view.is_null() || msg_send![view, isHidden] {
        return (true, 0);
    }
    let is_button: bool = msg_send![view, isKindOfClass: class!(NSButton)];
    let mut ok = true;
    let mut visible_labels = 0;
    // The information-only prompt collapses "Remind Me Later" to a 1pt-wide frame (it hides the
    // button by geometry, not by `isHidden`). Its label is narrower than one glyph and cannot
    // wrap, so a fit check would report a failure the user never sees.
    let button_visible: bool = if is_button {
        let frame: NSRect = msg_send![view, frame];
        frame.size.width > 2.0
    } else {
        false
    };
    if is_button && button_visible {
        let subviews: *mut AnyObject = msg_send![view, subviews];
        if !subviews.is_null() {
            let count: usize = msg_send![subviews, count];
            for index in 0..count {
                let label: *mut AnyObject = msg_send![subviews, objectAtIndex: index as isize];
                if label.is_null() || !msg_send![label, isKindOfClass: class!(NSTextField)] {
                    continue;
                }
                let text: *mut AnyObject = msg_send![label, stringValue];
                if nsstring_to_string(text).is_empty() {
                    continue;
                }
                let frame: NSRect = msg_send![label, frame];
                // The information-only prompt collapses "Remind Me Later" to a 1pt-wide frame,
                // so its label is narrower than one glyph and cannot wrap. It is not shown, and
                // reading that as a failure reports a defect the user never sees.
                if frame.size.width <= 2.0 {
                    continue;
                }
                visible_labels += 1;
                // Single-line button titles do not acquire the multiline role's line-height floor.
                let required =
                    crate::settings::widgets::full_wrapped_text_size(label, frame.size.width)
                        .map(|size| size.height)
                        .unwrap_or(0.0);
                if !required.is_finite() || required > frame.size.height + 1.0 {
                    log_info!(
                        "[smoke-update-prompts] button text does not fit: text={:?}, required_h={:.1}, frame={:?}",
                        nsstring_to_string(text),
                        required,
                        frame
                    );
                    ok = false;
                }
            }
        }
    }
    let subviews: *mut AnyObject = msg_send![view, subviews];
    if !subviews.is_null() {
        let count: usize = msg_send![subviews, count];
        for index in 0..count {
            let child: *mut AnyObject = msg_send![subviews, objectAtIndex: index as isize];
            let (child_ok, child_labels) = update_prompt_button_labels_fit(child);
            ok &= child_ok;
            visible_labels += child_labels;
        }
    }
    (ok, visible_labels)
}

/// Construct each real update prompt state with localized button text and no Sparkle dependency.
/// The smoke caller runs this on the AppKit main thread for each supported locale. Each stage is
/// shown as a key window, so this runner takes keyboard focus and must only be run with user consent.
pub(crate) fn smoke_update_prompt_layouts() -> bool {
    crate::debug_assert_main_thread();
    const STAGES: [(isize, bool); 4] = [(0, false), (1, false), (2, false), (2, true)];
    let original_locale = crate::i18n::current_locale();
    let mut ok = unsafe { crate::settings::widgets::smoke_text_field_line_fragments() };
    if !ok {
        log_info!(
            "[smoke-update-prompts] NSTextField TextKit fragments do not match their font-size ratios"
        );
    }
    unsafe {
        for locale in ["en", "zh-Hans", "zh-Hant"] {
            crate::i18n::apply_config_locale(locale);
            for (stage, information_only) in STAGES {
                make_custom_update_found_window(
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    stage,
                    information_only,
                    std::ptr::null_mut(),
                );
                let window = UPDATE_UI_STATE.lock().unwrap().window as *mut AnyObject;
                let content: *mut AnyObject = msg_send![window, contentView];
                let (fits, labels) = update_prompt_button_labels_fit(content);
                // Title plus message: the text this prompt shows is never truncated, whatever the
                // locale or the app name length.
                let (text_fits, text_labels) =
                    update_prompt_text_labels_fit(content, true, PROMPT_WINDOW_W);
                if let Some(dir) = crate::dev_flags::value("dump-update-prompts") {
                    let path =
                        format!("{dir}/prompt-{locale}-stage{stage}-info{information_only}.png");
                    if dump_prompt_view(content, &path) {
                        log_info!("[dump-update-prompts] wrote {path}");
                    }
                }
                let expected_min = if information_only { 2 } else { 3 };
                if !fits || labels < expected_min || !text_fits || text_labels < 2 {
                    log_info!(
                        "[smoke-update-prompts] failed locale={locale}, stage={stage}, information_only={information_only}, labels={labels}, text_fits={text_fits}, text_labels={text_labels}"
                    );
                    ok = false;
                }
                close_custom_update_window();
            }
        }
        crate::i18n::apply_config_locale(&original_locale);
    }
    ok
}

/// Render `view` to a PNG at `path`, for the development switch `--dump-update-prompts`.
///
/// The prompt windows are shown and torn down within one run, so a screenshot cannot catch them;
/// this captures the same view hierarchy the user would see, without depending on the screen.
/// Returns whether the file was actually written, so a caller never reports success for an
/// unwritable directory and leaves an older image to be read as this run's evidence.
unsafe fn dump_prompt_view(view: *mut AnyObject, path: &str) -> bool {
    let bounds: NSRect = msg_send![view, bounds];
    if bounds.size.width <= 0.0 || bounds.size.height <= 0.0 {
        log_info!("[dump-prompt] empty view; nothing written to {path}");
        return false;
    }
    // Both the bitmap and the encoded data are +0 autoreleased objects. A raw-pointer
    // `msg_send!` adds no ownership, so the pool releases them; releasing the bitmap here
    // consumed ownership the pool still holds, and the next run-loop pool pop released an
    // already-deallocated object (`EXC_BAD_ACCESS` in `objc_release`).
    let rep: *mut AnyObject = msg_send![view, bitmapImageRepForCachingDisplayInRect: bounds];
    if rep.is_null() {
        log_info!("[dump-prompt] no bitmap for {path}");
        return false;
    }
    let _: () = msg_send![view, cacheDisplayInRect: bounds, toBitmapImageRep: rep];
    let empty: *mut AnyObject = msg_send![class!(NSDictionary), dictionary];
    let data: *mut AnyObject = msg_send![
        rep,
        representationUsingType: 4isize, // NSBitmapImageFileTypePNG
        properties: empty
    ];
    if data.is_null() {
        log_info!("[dump-prompt] PNG encoding failed for {path}");
        return false;
    }
    let path_ns = make_nsstring(path);
    let written: bool = msg_send![data, writeToFile: path_ns, atomically: true];
    crate::ffi::CFRelease(path_ns as *const c_void);
    if !written {
        log_info!("[dump-prompt] could not write {path}");
    }
    written
}

fn format_download_bytes(bytes: u64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    if bytes == 0 {
        return "0 MB".to_string();
    }
    format!("{:.1} MB", bytes as f64 / MB)
}

unsafe fn update_download_progress_ui() {
    let (progress, status_label, expected, received) = {
        let ui = UPDATE_UI_STATE.lock().unwrap();
        (
            ui.progress,
            ui.status_label,
            ui.expected_length,
            ui.received_length,
        )
    };
    if progress == 0 {
        return;
    }

    let progress = progress as *mut AnyObject;
    if expected > 0 {
        let fraction = (received as f64 / expected as f64).clamp(0.0, 1.0);
        let _: () = msg_send![progress, setIndeterminate: false];
        let _: () = msg_send![progress, setDoubleValue: fraction];
    }
    if status_label != 0 {
        let downloaded = format_download_bytes(received);
        let total = if expected > 0 {
            format_download_bytes(expected)
        } else {
            "—".to_string()
        };
        let text = tf(
            "settings.update_download_progress",
            &[("downloaded", &downloaded), ("total", &total)],
        );
        set_string_value(status_label as *mut AnyObject, &text);
    }
}

/// Build the download/extraction window without Sparkle's standard icon-bearing window.
unsafe fn make_custom_download_window(driver: *mut c_void, cancellation: *mut c_void) {
    close_custom_update_window();

    let app = app_display_name();
    let target = render_target(INLINE_UPDATE_HEIGHT);
    let window_w = 560.0;
    let (content, window) = if target.host.is_null() {
        let window_frame = NSRect::new(
            NSPoint::new(0.0, 0.0),
            NSSize::new(window_w, INLINE_UPDATE_HEIGHT),
        );
        let window: *mut AnyObject = msg_send![class!(NSWindow), alloc];
        let window: *mut AnyObject = msg_send![
            window,
            initWithContentRect: window_frame,
            styleMask: 1u64,
            backing: 2u64,
            defer: false
        ];
        if window.is_null() {
            return;
        }
        let window_title = tf("settings.update_downloading_window_title", &[("app", &app)]);
        let window_title_ns = make_nsstring(&window_title);
        let _: () = msg_send![window, setTitle: window_title_ns];
        crate::ffi::CFRelease(window_title_ns as *const c_void);
        let _: () = msg_send![window, setReleasedWhenClosed: false];
        (msg_send![window, contentView], window)
    } else {
        (target.parent, std::ptr::null_mut())
    };
    let downloading_text = t("settings.update_downloading");
    let title_frame = prompt_heading_frame(
        window_w,
        100.0,
        &downloading_text,
        crate::theme::FONT_PAGE_TITLE,
    );
    let title = prompt_heading_field(
        &downloading_text,
        title_frame,
        crate::theme::FONT_PAGE_TITLE,
        crate::theme::FONT_WEIGHT_BOLD,
    );
    add_control(target, window_w, title, title_frame, content);
    // prompt_heading_field returns alloc/init +1; the superview retains it, so balance here.
    release_obj(title);

    let progress: *mut AnyObject = msg_send![class!(NSProgressIndicator), alloc];
    let progress: *mut AnyObject = msg_send![
        progress,
        initWithFrame: NSRect::new(NSPoint::new(32.0, 68.0), NSSize::new(496.0, 18.0))
    ];
    let _: () = msg_send![progress, setIndeterminate: false];
    let _: () = msg_send![progress, setMinValue: 0.0f64];
    let _: () = msg_send![progress, setMaxValue: 1.0f64];
    let _: () = msg_send![progress, setDoubleValue: 0.0f64];
    add_control(
        target,
        window_w,
        progress,
        NSRect::new(NSPoint::new(32.0, 68.0), NSSize::new(496.0, 18.0)),
        content,
    );

    let status: *mut AnyObject = msg_send![class!(NSTextField), alloc];
    let status: *mut AnyObject = msg_send![
        status,
        initWithFrame: NSRect::new(NSPoint::new(32.0, 40.0), NSSize::new(496.0, 24.0))
    ];
    let initial_status = tf(
        "settings.update_download_progress",
        &[("downloaded", "0 MB"), ("total", "—")],
    );
    set_string_value(status, &initial_status);
    let _: () = msg_send![status, setBezeled: false];
    let _: () = msg_send![status, setDrawsBackground: false];
    let _: () = msg_send![status, setEditable: false];
    let _: () = msg_send![status, setSelectable: false];
    let status_font: *mut AnyObject =
        msg_send![class!(NSFont), systemFontOfSize: crate::theme::FONT_CONTROL];
    let _: () = msg_send![status, setFont: status_font];
    add_control(
        target,
        window_w,
        status,
        NSRect::new(NSPoint::new(32.0, 40.0), NSSize::new(496.0, 24.0)),
        content,
    );

    let cancel: *mut AnyObject = msg_send![class!(NSButton), alloc];
    let cancel: *mut AnyObject = msg_send![
        cancel,
        initWithFrame: NSRect::new(NSPoint::new(390.0, 4.0), NSSize::new(138.0, 30.0))
    ];
    let cancel_title = make_nsstring(&t("settings.btn_cancel"));
    let _: () = msg_send![cancel, setTitle: cancel_title];
    crate::ffi::CFRelease(cancel_title as *const c_void);
    let _: () = msg_send![cancel, setBezelStyle: 1u64];
    let _: () = msg_send![cancel, setTarget: driver as *mut AnyObject];
    let _: () = msg_send![cancel, setAction: sel!(cancelCustomDownload:)];
    add_control(
        target,
        window_w,
        cancel,
        NSRect::new(NSPoint::new(390.0, 4.0), NSSize::new(138.0, 30.0)),
        content,
    );

    let copied_cancellation = copy_block(cancellation) as usize;
    let mut ui = UPDATE_UI_STATE.lock().unwrap();
    ui.window = window as usize;
    ui.cancellation = copied_cancellation;
    ui.progress = progress as usize;
    ui.status_label = status as usize;
    ui.cancel_button = cancel as usize;
    ui.expected_length = 0;
    ui.received_length = 0;

    if !window.is_null() {
        let _: () = msg_send![window, center];
        let _: () = msg_send![window, makeKeyAndOrderFront: std::ptr::null_mut::<AnyObject>()];
    }
}

unsafe fn set_download_status(text: &str, indeterminate: bool) {
    let (progress, status_label, cancel_button) = {
        let ui = UPDATE_UI_STATE.lock().unwrap();
        (ui.progress, ui.status_label, ui.cancel_button)
    };
    if progress != 0 {
        let progress = progress as *mut AnyObject;
        let _: () = msg_send![progress, setIndeterminate: indeterminate];
        if indeterminate {
            let _: () = msg_send![progress, startAnimation: std::ptr::null_mut::<AnyObject>()];
        }
    }
    if status_label != 0 {
        set_string_value(status_label as *mut AnyObject, text);
    }
    if !indeterminate && cancel_button != 0 {
        let _: () = msg_send![cancel_button as *mut AnyObject, setEnabled: false];
    }
}

unsafe fn clear_download_cancellation() {
    let (cancel_button, cancellation) = {
        let mut ui = UPDATE_UI_STATE.lock().unwrap();
        let cancellation = ui.cancellation;
        ui.cancellation = 0;
        (ui.cancel_button, cancellation)
    };
    if cancel_button != 0 {
        let _: () = msg_send![cancel_button as *mut AnyObject, setEnabled: false];
    }
    release_block(cancellation);
}

unsafe fn set_custom_window_title(text: &str) {
    let ui = UPDATE_UI_STATE.lock().unwrap();
    // Inline mode has no window title bar, so this is a no-op.
    if ui.window != 0 {
        let title_ns = make_nsstring(text);
        let _: () = msg_send![ui.window as *mut AnyObject, setTitle: title_ns];
        crate::ffi::CFRelease(title_ns as *const c_void);
    }
}

/// Build the ready-to-install choice window while preserving Sparkle's three choices.
unsafe fn make_custom_choice_window(
    driver: *mut c_void,
    reply: *mut c_void,
    title_text: &str,
    message_text: &str,
) {
    close_custom_update_window();
    // Use the same 560pt design width as the download phase so inline content keeps a stable width.
    let window_w = 560.0;
    let layout_scale = prompt_layout_scale(window_w);
    let button_y = 14.0;
    let button_w = 300.0 * layout_scale;
    let button = crate::settings::components::SettingsButton::action(
        NSRect::new(NSPoint::new(130.0, button_y), NSSize::new(300.0, 36.0)),
        &t("settings.btn_install_update"),
        driver as *mut AnyObject,
        sel!(installCustomUpdate:),
        crate::settings::components::SettingsButtonRole::Primary,
    );
    let button_h =
        crate::settings::widgets::configure_settings_button_wrapping(button, button_w, 3).max(36.0);
    let message_h = 44.0;
    let title_frame =
        prompt_heading_frame(window_w, 0.0, title_text, crate::theme::FONT_SIDEBAR_TITLE);
    let title_h = title_frame.size.height;
    let message_y = button_y + button_h + 4.0;
    let title_y = message_y + message_h + 10.0;
    // Keep a small top inset after the title instead of reserving the old empty check-button
    // area above the ready-to-install content.
    let window_h = title_y + title_h + 8.0;
    let target = render_target(window_h);
    let (content, window) = if target.host.is_null() {
        let window_frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(window_w, window_h));
        let window: *mut AnyObject = msg_send![class!(NSWindow), alloc];
        let window: *mut AnyObject = msg_send![
            window,
            initWithContentRect: window_frame,
            styleMask: 1u64,
            backing: 2u64,
            defer: false
        ];
        if window.is_null() {
            return;
        }
        let window_title = make_nsstring(&t("settings.update_window_title"));
        let _: () = msg_send![window, setTitle: window_title];
        crate::ffi::CFRelease(window_title as *const c_void);
        let _: () = msg_send![window, setReleasedWhenClosed: false];
        (msg_send![window, contentView], window)
    } else {
        (target.parent, std::ptr::null_mut())
    };
    let title_frame = NSRect::new(
        NSPoint::new(title_frame.origin.x, title_y),
        title_frame.size,
    );
    let title = prompt_heading_field(
        title_text,
        title_frame,
        crate::theme::FONT_SIDEBAR_TITLE,
        crate::theme::FONT_WEIGHT_BOLD,
    );
    add_control(target, window_w, title, title_frame, content);
    // prompt_heading_field returns alloc/init +1; the superview retains it, so balance here.
    release_obj(title);

    let message: *mut AnyObject = msg_send![class!(NSTextField), alloc];
    let message: *mut AnyObject = msg_send![
        message,
        initWithFrame: NSRect::new(NSPoint::new(32.0, message_y), NSSize::new(496.0, message_h))
    ];
    set_string_value(message, message_text);
    let _: () = msg_send![message, setBezeled: false];
    let _: () = msg_send![message, setDrawsBackground: false];
    let _: () = msg_send![message, setEditable: false];
    let _: () = msg_send![message, setSelectable: false];
    let message_font: *mut AnyObject =
        msg_send![class!(NSFont), systemFontOfSize: crate::theme::FONT_CONTROL];
    let _: () = msg_send![message, setFont: message_font];
    let _: () = msg_send![message, setLineBreakMode: 0u64];
    let _: () = msg_send![message, setMaximumNumberOfLines: 0isize];
    add_control(
        target,
        window_w,
        message,
        NSRect::new(NSPoint::new(32.0, message_y), NSSize::new(496.0, message_h)),
        content,
    );

    // The update is already downloaded, so keep only the centered, wider install action.
    let install = button;
    let install_frame = NSRect::new(NSPoint::new(130.0, button_y), NSSize::new(300.0, button_h));
    let _: () = msg_send![install, setFrame: install_frame];
    add_control(target, window_w, install, install_frame, content);
    crate::settings::widgets::center_settings_button_label(install, button_h);
    crate::settings::widgets::refresh_settings_button_tracking(install);

    let copied_reply = copy_block(reply) as usize;
    let mut ui = UPDATE_UI_STATE.lock().unwrap();
    ui.window = window as usize;
    ui.update_reply = copied_reply;

    if !window.is_null() {
        let _: () = msg_send![window, center];
        let _: () = msg_send![window, makeKeyAndOrderFront: std::ptr::null_mut::<AnyObject>()];
    }
}

unsafe fn choose_custom_update(choice: isize) {
    let reply = {
        let mut ui = UPDATE_UI_STATE.lock().unwrap();
        let reply = ui.update_reply;
        ui.update_reply = 0;
        reply
    };
    // An explicit choice acknowledges the update marker even while the About page remains open.
    crate::settings::set_update_available(false);
    close_custom_update_window();
    // skip(0)/dismiss(2) end the flow and collapse the About page; install(1) continues downloading.
    if choice != 1 {
        crate::settings::collapse_update_section();
    }
    invoke_choice_reply(reply, choice);
    release_block(reply);
}

extern "C" fn install_custom_update(_this: *mut c_void, _cmd: Sel, _sender: *mut c_void) {
    callback_guard::void("install_custom_update", || {
        unsafe { choose_custom_update(1) };
    });
}

extern "C" fn open_information_update(_this: *mut c_void, _cmd: Sel, _sender: *mut c_void) {
    callback_guard::void("open_information_update", || unsafe {
        let (reply, url) = {
            let mut ui = UPDATE_UI_STATE.lock().unwrap();
            let reply = std::mem::take(&mut ui.update_reply);
            let url = std::mem::take(&mut ui.information_url);
            (reply, url)
        };
        crate::settings::collapse_update_section();
        close_custom_update_window();
        if is_safe_update_info_url(&url) {
            let url_ns = make_nsstring(&url);
            let url_obj: *mut AnyObject = msg_send![class!(NSURL), URLWithString: url_ns];
            let workspace: *mut AnyObject = msg_send![class!(NSWorkspace), sharedWorkspace];
            if !url_obj.is_null() {
                let _: bool = msg_send![workspace, openURL: url_obj];
            }
            crate::ffi::CFRelease(url_ns as *const c_void);
        }
        invoke_choice_reply(reply, 2);
        release_block(reply);
    });
}

extern "C" fn skip_custom_update(_this: *mut c_void, _cmd: Sel, _sender: *mut c_void) {
    callback_guard::void("skip_custom_update", || {
        // Only the Installing prompt's button cancels an installation; the Downloaded prompt's Skip
        // still only declines it, and neither may touch another update's transaction.
        let (kind, target) = {
            let state = UPDATE_UI_STATE.lock().unwrap();
            (state.prompt_kind, state.prompt_target_build.clone())
        };
        crate::finder_menu::recovery::note_install_skipped(kind == 2, &target);
        unsafe { choose_custom_update(0) };
    });
}

extern "C" fn dismiss_custom_update(_this: *mut c_void, _cmd: Sel, _sender: *mut c_void) {
    callback_guard::void("dismiss_custom_update", || {
        unsafe { choose_custom_update(2) };
    });
}

extern "C" fn cancel_custom_download(_this: *mut c_void, _cmd: Sel, _sender: *mut c_void) {
    callback_guard::void("cancel_custom_download", || unsafe {
        let cancellation = {
            let mut ui = UPDATE_UI_STATE.lock().unwrap();
            let cancellation = ui.cancellation;
            ui.cancellation = 0;
            drop(ui);
            cancellation
        };
        close_custom_update_window();
        crate::settings::collapse_update_section();
        invoke_block(cancellation);
        release_block(cancellation);
    });
}

extern "C" fn show_download_initiated(this: *mut c_void, _cmd: Sel, cancellation: *mut c_void) {
    callback_guard::void("show_download_initiated", || {
        unsafe { make_custom_download_window(this, cancellation) };
    });
}

extern "C" fn show_download_expected_length(_this: *mut c_void, _cmd: Sel, length: u64) {
    callback_guard::void("show_download_expected_length", || unsafe {
        let mut ui = UPDATE_UI_STATE.lock().unwrap();
        ui.expected_length = length;
        drop(ui);
        update_download_progress_ui();
    });
}

extern "C" fn show_download_received_data(_this: *mut c_void, _cmd: Sel, length: u64) {
    callback_guard::void("show_download_received_data", || unsafe {
        let mut ui = UPDATE_UI_STATE.lock().unwrap();
        ui.received_length = ui.received_length.saturating_add(length);
        drop(ui);
        update_download_progress_ui();
    });
}

extern "C" fn show_download_started_extracting(_this: *mut c_void, _cmd: Sel) {
    callback_guard::void("show_download_started_extracting", || unsafe {
        clear_download_cancellation();
        set_download_status(&t("settings.update_preparing"), true);
    });
}

extern "C" fn show_extraction_progress(_this: *mut c_void, _cmd: Sel, progress: f64) {
    callback_guard::void("show_extraction_progress", || unsafe {
        let progress_view = UPDATE_UI_STATE.lock().unwrap().progress;
        if progress_view != 0 {
            let progress_view = progress_view as *mut AnyObject;
            let _: () = msg_send![progress_view, setIndeterminate: false];
            let _: () = msg_send![progress_view, setDoubleValue: progress.clamp(0.0, 1.0)];
        }
        set_download_status(&t("settings.update_extracting"), false);
    });
}

extern "C" fn show_ready_to_install(this: *mut c_void, _cmd: Sel, reply: *mut c_void) {
    callback_guard::void("show_ready_to_install", || unsafe {
        let app = app_display_name();
        let message = tf("settings.update_ready_message", &[("app", &app)]);
        make_custom_choice_window(this, reply, &t("settings.update_ready_title"), &message);
    });
}

extern "C" fn retry_custom_installation(_this: *mut c_void, _cmd: Sel, _sender: *mut c_void) {
    callback_guard::void("retry_custom_installation", || unsafe {
        let retry = {
            let mut ui = UPDATE_UI_STATE.lock().unwrap();
            let retry = ui.retry_termination;
            ui.retry_termination = 0;
            drop(ui);
            retry
        };
        invoke_block(retry);
        release_block(retry);
    });
}

extern "C" fn show_installing_update(
    this: *mut c_void,
    _cmd: Sel,
    application_terminated: i8,
    retry_terminating_application: *mut c_void,
) {
    callback_guard::void("show_installing_update", || {
        unsafe {
            // Installation starts: record the current version as the pending marker; the new
            // instance announces via update_notice at startup (the Sparkle
            // showUpdateInstalledAndRelaunched callback is unreachable for automatic installs).
            let target_build = UPDATE_UI_STATE.lock().unwrap().prompt_target_build.clone();
            crate::update_notice::mark_install_started(
                &bundle_info_string("CFBundleVersion"),
                &target_build,
            );
            crate::update_notice::mark_permission_migration_source(&bundle_info_string(
                "CFBundleShortVersionString",
            ));
            let app = app_display_name();
            make_custom_download_window(this, std::ptr::null_mut());
            let window_title = tf("settings.update_installing_window_title", &[("app", &app)]);
            set_custom_window_title(&window_title);
            let status_key = if application_terminated != 0 {
                "settings.update_installing"
            } else {
                "settings.update_waiting_for_quit"
            };
            set_download_status(&t(status_key), true);

            let (cancel_button, retry) = {
                let mut ui = UPDATE_UI_STATE.lock().unwrap();
                ui.retry_termination = copy_block(retry_terminating_application) as usize;
                ui.waiting_for_quit = application_terminated == 0;
                let cancel_button = ui.cancel_button;
                let retry = ui.retry_termination;
                drop(ui);
                (cancel_button, retry)
            };
            if cancel_button != 0 {
                let button = cancel_button as *mut AnyObject;
                if application_terminated != 0 {
                    let _: () = msg_send![button, setHidden: true];
                } else {
                    let title = make_nsstring(&t("settings.btn_try_again"));
                    let _: () = msg_send![button, setTitle: title];
                    crate::ffi::CFRelease(title as *const c_void);
                    let _: () = msg_send![button, setEnabled: retry != 0];
                    let _: () = msg_send![button, setAction: sel!(retryCustomInstallation:)];
                }
            }
        }
    });
}

extern "C" fn show_update_installed(
    this: *mut c_void,
    _cmd: Sel,
    _relaunched: i8,
    acknowledgement: *mut c_void,
) {
    callback_guard::void("show_update_installed", || {
        unsafe {
            log_debug!(
                "[update-notice] driver callback showUpdateInstalledAndRelaunched fired (relaunched={})",
                _relaunched
            );
            crate::settings::set_update_available(false);
            // Sparkle calls this on the freshly relaunched instance after an install; besides
            // the in-app result window, post a system notification so a menu-bar app that
            // updated in the background is still visible to the user.
            let app = app_display_name();
            let version = bundle_info_string("CFBundleShortVersionString");
            crate::update_notice::post_update_installed(&app, &version);
            make_custom_result_window(
                this,
                acknowledgement,
                &t("settings.update_installed_title"),
                &t("settings.update_installed_message"),
            );
        }
    });
}

extern "C" fn show_update_release_notes(
    _this: *mut c_void,
    _cmd: Sel,
    _download_data: *mut c_void,
) {
    callback_guard::void("show_update_release_notes", || {});
}

extern "C" fn show_update_release_notes_failed(_this: *mut c_void, _cmd: Sel, _error: *mut c_void) {
    callback_guard::void("show_update_release_notes_failed", || {});
}

/// Which window a "bring the update prompt forward" request must raise: the host's settings window for a
/// prompt rendered inline, the standalone popup otherwise. Pure (the stored windows are addresses), so the
/// two targets stay paired with `teardown_closes_standalone`.
fn focus_window_for_prompt(prompt_inline: bool, host_window: usize, popup_window: usize) -> usize {
    if prompt_inline {
        host_window
    } else {
        popup_window
    }
}

extern "C" fn show_update_in_focus(_this: *mut c_void, _cmd: Sel) {
    callback_guard::void("show_update_in_focus", || {
        unsafe {
            let ui = UPDATE_UI_STATE.lock().unwrap();
            // Where this prompt was rendered, not where a prompt would be rendered now: showing or hiding the
            // settings window after the prompt appeared must not move the focus request to the other surface.
            let window = focus_window_for_prompt(ui.prompt_inline, ui.host_window, ui.window);
            let inline = ui.prompt_inline;
            drop(ui);
            if inline {
                // The prompt lives in the About page, and the user may have switched to another page since it
                // appeared: bringing the prompt forward means bringing its page forward too.
                crate::settings::show_settings_page(crate::settings::SETTINGS_ABOUT_PAGE_INDEX);
            }
            if window != 0 {
                let window = window as *mut AnyObject;
                let _: () =
                    msg_send![window, makeKeyAndOrderFront: std::ptr::null_mut::<AnyObject>()];
            }
        }
    });
}

extern "C" fn toggle_automatic_update(_this: *mut c_void, _cmd: Sel, sender: *mut c_void) {
    callback_guard::void("toggle_automatic_update", || unsafe {
        let sender = sender as *mut AnyObject;
        let checked: isize = msg_send![sender, state];
        let updater = state()
            .lock()
            .unwrap()
            .as_ref()
            .map_or(std::ptr::null_mut(), |current| current.updater);
        if !updater.is_null() {
            send_void_bool(
                updater,
                sel!(setAutomaticallyDownloadsUpdates:),
                checked != 0,
            );
        }
    });
}

extern "C" fn show_user_initiated_update_check(
    this: *mut c_void,
    _cmd: Sel,
    cancellation: *mut c_void,
) {
    callback_guard::void("show_user_initiated_update_check", || {
        unsafe {
            log_debug!("Sparkle update check started");
            log_update_network_context();
            // When inline, just switch the button to "Checking…" and disable it; no popup or extras.
            if UPDATE_UI_STATE.lock().unwrap().host_view != 0 {
                begin_inline_check();
                return;
            }
            make_custom_update_window(this, cancellation)
        };
    });
}

extern "C" fn cancel_custom_update_check(_this: *mut c_void, _cmd: Sel, _sender: *mut c_void) {
    callback_guard::void("cancel_custom_update_check", || unsafe {
        let cancellation = UPDATE_UI_STATE.lock().unwrap().cancellation;
        invoke_block(cancellation);
        close_custom_update_window();
        reset_check_button();
        crate::settings::collapse_update_section();
    });
}

extern "C" fn acknowledge_custom_update_result(
    _this: *mut c_void,
    _cmd: Sel,
    _sender: *mut c_void,
) {
    callback_guard::void("acknowledge_custom_update_result", || unsafe {
        let acknowledgement = UPDATE_UI_STATE.lock().unwrap().acknowledgement;
        invoke_block(acknowledgement);
        close_custom_update_window();
        crate::settings::collapse_update_section();
    });
}

extern "C" fn show_update_found(
    this: *mut c_void,
    _cmd: Sel,
    item: *mut c_void,
    state: *mut c_void,
    reply: *mut c_void,
) {
    callback_guard::void("show_update_found", || {
        unsafe {
            let information_only: bool = msg_send![item as *mut AnyObject, isInformationOnlyUpdate];
            let stage: isize = msg_send![state as *mut AnyObject, stage];
            // Informational only: a found update is never a restore basis. Only Sparkle's install
            // lifecycle (the updater delegate) may schedule a restore.
            let target_build: *mut AnyObject = msg_send![item as *mut AnyObject, versionString];
            let target_build = nsstring_to_string(target_build);
            let display_version: *mut AnyObject =
                msg_send![item as *mut AnyObject, displayVersionString];
            crate::finder_menu::recovery::note_update_found(
                &target_build,
                &nsstring_to_string(display_version),
            );
            // A scheduled background check that finds an update must not pop a window: post a
            // system notification instead and reply Later (reminded at the next check). Clicking
            // the banner opens Settings > About and starts a user-initiated check there.
            let user_initiated: bool = msg_send![state as *mut AnyObject, userInitiated];
            // Informational updates have no installable payload; keep them out of the actionable badge.
            crate::settings::set_update_available(!information_only);
            let auto_download = crate::config::CONFIG
                .read()
                .unwrap()
                .updates
                .automatically_download;
            if !user_initiated && (!auto_download || information_only) {
                let app = app_display_name();
                let display_version: *mut AnyObject =
                    msg_send![item as *mut AnyObject, displayVersionString];
                let display_version = nsstring_to_string(display_version);
                crate::update_notice::post_update_available(&app, &display_version);
                invoke_choice_reply(reply as usize, 2); // Later / remind me later
                return;
            }
            // Inline found an update: end the checking phase and restore the button default; the
            // update controls remain rendered in the About page.
            if UPDATE_UI_STATE.lock().unwrap().host_view != 0 {
                clear_inline_check();
                reset_check_button();
            }
            make_custom_update_found_window(this, item, stage, information_only, reply);
        }
    });
}

extern "C" fn show_update_not_found(
    this: *mut c_void,
    _cmd: Sel,
    _error: *mut c_void,
    acknowledgement: *mut c_void,
) {
    callback_guard::void("show_update_not_found", || {
        unsafe {
            log_sparkle_error("showUpdateNotFoundWithError", _error);
            crate::settings::set_update_available(false);
            // When inline, switch the button to "You're up to date" and re-enable it; no popup.
            if UPDATE_UI_STATE.lock().unwrap().host_view != 0 {
                clear_inline_check();
                set_check_button_status(&t("settings.btn_up_to_date"), true);
                // Acknowledge the inline result so Sparkle can finish its session and accept later checks.
                invoke_block(acknowledgement as usize);
                crate::settings::collapse_update_section();
                return;
            }
            make_custom_result_window(
                this,
                acknowledgement,
                &t("settings.update_up_to_date_title"),
                &t("settings.update_up_to_date_message"),
            );
        }
    });
}

extern "C" fn show_updater_error(
    this: *mut c_void,
    _cmd: Sel,
    _error: *mut c_void,
    acknowledgement: *mut c_void,
) {
    callback_guard::void("show_updater_error", || {
        unsafe {
            log_sparkle_error("showUpdaterError", _error);
            // Only an error that terminated a scheduled installation may revoke the Finder-extension
            // restore transaction; a "no update" result or a later cycle must not (see recovery.rs).
            let (error_code, error_domain) = if _error.is_null() {
                (0, String::new())
            } else {
                let error = _error as *mut AnyObject;
                let code: isize = msg_send![error, code];
                let domain: *mut AnyObject = msg_send![error, domain];
                (code, nsstring_to_string(domain))
            };
            crate::finder_menu::recovery::note_update_error(error_code, &error_domain);
            // When inline, offer a retry on the button and re-enable it; no popup is shown.
            if UPDATE_UI_STATE.lock().unwrap().host_view != 0 {
                clear_inline_check();
                set_check_button_status(&t("settings.btn_retry_update_check"), true);
                // Acknowledge the inline error so Sparkle can finish its session and accept retries.
                invoke_block(acknowledgement as usize);
                crate::settings::collapse_update_section();
                return;
            }
            make_custom_result_window(
                this,
                acknowledgement,
                &t("settings.update_check_error_title"),
                &t("settings.update_check_error_message"),
            );
        }
    });
}

extern "C" fn dismiss_update_installation(this: *mut c_void, _cmd: Sel) {
    callback_guard::void("dismiss_update_installation", || unsafe {
        close_custom_update_window();
        crate::settings::collapse_update_section();
        call_super_no_arguments(this, sel!(dismissUpdateInstallation));
    });
}

unsafe fn custom_driver_class() -> *mut AnyObject {
    // register_once owns the slot: `initialize` is idempotent by contract, and re-registering the
    // same class name would give objc_allocateClassPair a name the runtime already owns.
    crate::ffi::StaticClass::register_once(
        &CUSTOM_DRIVER_DEFINED_CLASS,
        c"OhMyTabSparkleUserDriver",
        || unsafe {
            let superclass = AnyClass::get(c"SPUStandardUserDriver")
                .expect("Sparkle standard user driver class is loaded");
            let superclass_ptr = superclass as *const AnyClass as *mut AnyObject;

            let class_name = c"OhMyTabSparkleUserDriver";
            let cls = objc_allocateClassPair(superclass_ptr, class_name.as_ptr(), 0);
            assert!(
                !cls.is_null(),
                "dynamic class {} could not be allocated; is it registered twice?",
                class_name.to_string_lossy()
            );

            let types_one_object = CString::new("v@:@").unwrap();
            let types_two_objects = CString::new("v@:@@").unwrap();
            let types_three_objects = CString::new("v@:@@@").unwrap();
            let types_no_arguments = CString::new("v@:").unwrap();
            let types_uint64 = CString::new("v@:Q").unwrap();
            let types_double = CString::new("v@:d").unwrap();
            let types_bool_object = CString::new("v@:c@").unwrap();
            class_addMethod(
                cls,
                sel!(showUpdatePermissionRequest:reply:),
                show_update_permission as *mut c_void,
                types_two_objects.as_ptr(),
            );
            class_addMethod(
                cls,
                sel!(showUserInitiatedUpdateCheckWithCancellation:),
                show_user_initiated_update_check as *mut c_void,
                types_one_object.as_ptr(),
            );
            class_addMethod(
                cls,
                sel!(cancelCustomUpdateCheck:),
                cancel_custom_update_check as *mut c_void,
                types_one_object.as_ptr(),
            );
            class_addMethod(
                cls,
                sel!(acknowledgeCustomUpdateResult:),
                acknowledge_custom_update_result as *mut c_void,
                types_one_object.as_ptr(),
            );
            class_addMethod(
                cls,
                sel!(showUpdateFoundWithAppcastItem:state:reply:),
                show_update_found as *mut c_void,
                types_three_objects.as_ptr(),
            );
            class_addMethod(
                cls,
                sel!(showDownloadInitiatedWithCancellation:),
                show_download_initiated as *mut c_void,
                types_one_object.as_ptr(),
            );
            class_addMethod(
                cls,
                sel!(cancelCustomDownload:),
                cancel_custom_download as *mut c_void,
                types_one_object.as_ptr(),
            );
            class_addMethod(
                cls,
                sel!(showDownloadDidReceiveExpectedContentLength:),
                show_download_expected_length as *mut c_void,
                types_uint64.as_ptr(),
            );
            class_addMethod(
                cls,
                sel!(showDownloadDidReceiveDataOfLength:),
                show_download_received_data as *mut c_void,
                types_uint64.as_ptr(),
            );
            class_addMethod(
                cls,
                sel!(showDownloadDidStartExtractingUpdate),
                show_download_started_extracting as *mut c_void,
                types_no_arguments.as_ptr(),
            );
            class_addMethod(
                cls,
                sel!(showExtractionReceivedProgress:),
                show_extraction_progress as *mut c_void,
                types_double.as_ptr(),
            );
            class_addMethod(
                cls,
                sel!(showReadyToInstallAndRelaunch:),
                show_ready_to_install as *mut c_void,
                types_one_object.as_ptr(),
            );
            class_addMethod(
                cls,
                sel!(showInstallingUpdateWithApplicationTerminated:retryTerminatingApplication:),
                show_installing_update as *mut c_void,
                types_bool_object.as_ptr(),
            );
            class_addMethod(
                cls,
                sel!(showUpdateInstalledAndRelaunched:acknowledgement:),
                show_update_installed as *mut c_void,
                types_bool_object.as_ptr(),
            );
            class_addMethod(
                cls,
                sel!(showUpdateReleaseNotesWithDownloadData:),
                show_update_release_notes as *mut c_void,
                types_one_object.as_ptr(),
            );
            class_addMethod(
                cls,
                sel!(showUpdateReleaseNotesFailedToDownloadWithError:),
                show_update_release_notes_failed as *mut c_void,
                types_one_object.as_ptr(),
            );
            class_addMethod(
                cls,
                sel!(showUpdateInFocus),
                show_update_in_focus as *mut c_void,
                types_no_arguments.as_ptr(),
            );
            class_addMethod(
                cls,
                sel!(installCustomUpdate:),
                install_custom_update as *mut c_void,
                types_one_object.as_ptr(),
            );
            class_addMethod(
                cls,
                sel!(openInformationUpdate:),
                open_information_update as *mut c_void,
                types_one_object.as_ptr(),
            );
            class_addMethod(
                cls,
                sel!(skipCustomUpdate:),
                skip_custom_update as *mut c_void,
                types_one_object.as_ptr(),
            );
            class_addMethod(
                cls,
                sel!(dismissCustomUpdate:),
                dismiss_custom_update as *mut c_void,
                types_one_object.as_ptr(),
            );
            class_addMethod(
                cls,
                sel!(toggleAutomaticUpdate:),
                toggle_automatic_update as *mut c_void,
                types_one_object.as_ptr(),
            );
            class_addMethod(
                cls,
                sel!(retryCustomInstallation:),
                retry_custom_installation as *mut c_void,
                types_one_object.as_ptr(),
            );
            class_addMethod(
                cls,
                sel!(allowAutomaticUpdate:),
                allow_automatic_update as *mut c_void,
                types_one_object.as_ptr(),
            );
            class_addMethod(
                cls,
                sel!(deferAutomaticUpdate:),
                defer_automatic_update as *mut c_void,
                types_one_object.as_ptr(),
            );
            class_addMethod(
                cls,
                sel!(showUpdateNotFoundWithError:acknowledgement:),
                show_update_not_found as *mut c_void,
                types_two_objects.as_ptr(),
            );
            class_addMethod(
                cls,
                sel!(showUpdaterError:acknowledgement:),
                show_updater_error as *mut c_void,
                types_two_objects.as_ptr(),
            );
            class_addMethod(
                cls,
                sel!(dismissUpdateInstallation),
                dismiss_update_installation as *mut c_void,
                types_no_arguments.as_ptr(),
            );
            objc_registerClassPair(cls);
            crate::ffi::StaticClass::defining(cls)
        },
    )
    .0 as *mut AnyObject
}

/// The SPUUpdaterDelegate that records the install lifecycle for the Finder-extension restore.
///
/// Only the three methods the restore decision needs are implemented; everything else stays with
/// Sparkle's defaults. The type-driven registration derives the per-architecture BOOL encoding
/// ('B' on arm64, 'c' on Intel) instead of hard-coding one, and the encoding test below pins it.
fn updater_delegate_class() -> *mut AnyObject {
    static CLASS: OnceLock<crate::ffi::StaticClass> = OnceLock::new();
    let class = crate::ffi::StaticClass::register_once(&CLASS, c"OhMyTabUpdaterDelegate", || {
        crate::ffi::build_class(
            c"OhMyTabUpdaterDelegate",
            class!(NSObject),
            |builder| unsafe {
                builder.add_method::<AnyObject, _>(
                    sel!(updater:willInstallUpdate:),
                    on_will_install_update
                        as unsafe extern "C" fn(
                            *mut AnyObject,
                            Sel,
                            *mut AnyObject,
                            *mut AnyObject,
                        ),
                );
                builder.add_method::<AnyObject, _>(
                    sel!(updater:willInstallUpdateOnQuit:immediateInstallationBlock:),
                    on_will_install_update_on_quit
                        as unsafe extern "C" fn(
                            *mut AnyObject,
                            Sel,
                            *mut AnyObject,
                            *mut AnyObject,
                            *mut AnyObject,
                        ) -> Bool,
                );
                builder.add_method::<AnyObject, _>(
                    sel!(updater:didAbortWithError:),
                    on_updater_did_abort
                        as unsafe extern "C" fn(
                            *mut AnyObject,
                            Sel,
                            *mut AnyObject,
                            *mut AnyObject,
                        ),
                );
            },
        )
    });
    class.0 as *mut AnyObject
}

/// The delegate instance, retained for the process lifetime: SPUUpdater holds only a weak reference.
fn updater_delegate() -> *mut AnyObject {
    static INSTANCE: OnceLock<usize> = OnceLock::new();
    let instance = *INSTANCE.get_or_init(|| {
        let class = updater_delegate_class();
        let instance: *mut AnyObject = unsafe { msg_send![class, new] };
        instance as usize
    });
    instance as *mut AnyObject
}

/// The build an appcast item will install: Sparkle's versionString is the CFBundleVersion.
unsafe fn update_item_build(item: *mut AnyObject) -> String {
    if item.is_null() {
        return String::new();
    }
    let version: *mut AnyObject = msg_send![item, versionString];
    nsstring_to_string(version)
}

extern "C" fn on_will_install_update(
    _this: *mut AnyObject,
    _cmd: Sel,
    _updater: *mut AnyObject,
    item: *mut AnyObject,
) {
    callback_guard::void("updater_will_install_update", || unsafe {
        crate::finder_menu::recovery::note_install_scheduled(&update_item_build(item));
    });
}

/// Return NO so Sparkle keeps its own install scheduling and the termination sequence; the
/// transaction is only recorded here.
extern "C" fn on_will_install_update_on_quit(
    _this: *mut AnyObject,
    _cmd: Sel,
    _updater: *mut AnyObject,
    item: *mut AnyObject,
    _immediate_install: *mut AnyObject,
) -> Bool {
    callback_guard::value("updater_will_install_update_on_quit", Bool::NO, || unsafe {
        note_install_on_quit(
            &update_item_build(item),
            &bundle_info_string("CFBundleVersion"),
            &bundle_info_string("CFBundleShortVersionString"),
        );
        Bool::NO
    })
}

/// Record an install Sparkle will perform after this process quits, following an automatic
/// background download. The user-driver's install callback never runs on this path, so without
/// these markers the new build finds no pending notice and never announces that it was updated.
fn note_install_on_quit(target_build: &str, current_build: &str, current_short_version: &str) {
    crate::finder_menu::recovery::note_install_scheduled(target_build);
    crate::update_notice::mark_install_started(current_build, target_build);
    crate::update_notice::mark_permission_migration_source(current_short_version);
}

extern "C" fn on_updater_did_abort(
    _this: *mut AnyObject,
    _cmd: Sel,
    _updater: *mut AnyObject,
    error: *mut AnyObject,
) {
    callback_guard::void("updater_did_abort", || unsafe {
        let (code, domain) = if error.is_null() {
            (0, String::new())
        } else {
            let code: isize = msg_send![error, code];
            let domain: *mut AnyObject = msg_send![error, domain];
            (code, nsstring_to_string(domain))
        };
        crate::finder_menu::recovery::note_update_error(code, &domain);
    });
}

/// Start Sparkle if its framework is available in the current app bundle.
///
/// This is idempotent. Returning `false` means the app is running without Sparkle (for example,
/// a raw `cargo run` or a dev bundle built before the framework was copied), not that the app
/// itself failed to start.
pub(crate) fn initialize(automatically_check: bool) -> bool {
    // If the previous session completed an update install, announce it here.
    crate::update_notice::check_pending();
    // Test hook: `--test-update-notice` (optionally `=available`) posts the update notification
    // at startup so the pipeline (authorization/banner/i18n copy) can be verified without a real
    // Sparkle update.
    if let Some(mode) = crate::dev_flags::value("test-update-notice")
        // A bare switch means `=1` (the historical environment semantics); `=0` disables it.
        .map(|mode| {
            if mode.is_empty() {
                "1".to_string()
            } else {
                mode
            }
        })
        .filter(|mode| mode != "0")
    {
        let app = unsafe { app_display_name() };
        let version = unsafe { bundle_info_string("CFBundleShortVersionString") };
        // =available exercises the update-AVAILABLE notice (clicking it opens the update
        // window); any other value exercises the update-INSTALLED notice.
        if mode == "available" {
            crate::update_notice::post_update_available(&app, &version);
        } else {
            crate::update_notice::post_update_installed(&app, &version);
        }
    }
    let mut guard = state().lock().unwrap();
    if let Some(current) = guard.as_ref() {
        unsafe {
            send_void_bool(
                current.updater,
                sel!(setAutomaticallyChecksForUpdates:),
                automatically_check,
            );
        }
        return true;
    }

    let framework_handle = unsafe { load_framework() };
    if AnyClass::get(c"SPUStandardUserDriver").is_none() {
        log_info!(
            "Sparkle updater unavailable: Sparkle.framework not found; expected {}",
            framework_candidates().first().map_or_else(
                || "Contents/Frameworks/Sparkle.framework".to_string(),
                |p| p.display().to_string()
            )
        );
        return false;
    }
    let Some(updater_class) = AnyClass::get(c"SPUUpdater") else {
        log_info!("Sparkle updater unavailable: SPUUpdater class not found");
        return false;
    };

    let updater = unsafe {
        let main_bundle = send_id(
            class!(NSBundle) as *const _ as *mut AnyObject,
            sel!(mainBundle),
        );
        let driver_class = custom_driver_class();
        let driver_allocated = send_id(driver_class, sel!(alloc));
        let driver = {
            type Fn = unsafe extern "C" fn(
                *mut AnyObject,
                Sel,
                *mut AnyObject,
                *mut AnyObject,
            ) -> *mut AnyObject;
            let f: Fn = std::mem::transmute(objc_msgSend as *const ());
            f(
                driver_allocated,
                sel!(initWithHostBundle:delegate:),
                main_bundle,
                std::ptr::null_mut(),
            )
        };
        if driver.is_null() {
            log_info!("Sparkle updater failed to initialize its custom user driver");
            return false;
        }

        let updater_class_object = updater_class as *const AnyClass as *mut AnyObject;
        let updater_allocated = send_id(updater_class_object, sel!(alloc));
        let updater = send_id4(
            updater_allocated,
            sel!(initWithHostBundle:applicationBundle:userDriver:delegate:),
            main_bundle,
            main_bundle,
            driver,
            updater_delegate(),
        );
        release_obj(driver);
        updater
    };

    if updater.is_null() {
        log_info!("Sparkle updater failed to initialize SPUUpdater");
        return false;
    }

    unsafe {
        send_void_bool(
            updater,
            sel!(setAutomaticallyChecksForUpdates:),
            automatically_check,
        );
        // Apply the "automatically download and install" preference.
        let automatically_download = crate::config::CONFIG
            .read()
            .map(|cfg| cfg.updates.automatically_download)
            .unwrap_or(false);
        send_void_bool(
            updater,
            sel!(setAutomaticallyDownloadsUpdates:),
            automatically_download,
        );
        if !send_bool_ptr(updater, sel!(startUpdater:), std::ptr::null_mut()) {
            log_info!("Sparkle updater failed to start");
            release_obj(updater);
            return false;
        }
    }

    *guard = Some(UpdaterState {
        _framework_handle: framework_handle,
        updater,
    });
    // Sparkle reads the feed from the host bundle's SUFeedURL; log that actual value instead of a
    // misleading constant.
    let feed_url = unsafe { bundle_feed_url() };
    log_debug!(
        "Sparkle updater started with custom progress UI (automatic checks: {}, feed: {})",
        automatically_check,
        feed_url
    );
    true
}

/// Apply the About-page automatic-check setting to a running Sparkle updater.
pub(crate) fn set_automatic_checks(enabled: bool) {
    let guard = state().lock().unwrap();
    let Some(current) = guard.as_ref() else {
        return;
    };
    unsafe {
        send_void_bool(
            current.updater,
            sel!(setAutomaticallyChecksForUpdates:),
            enabled,
        );
    }
    log_debug!("Sparkle automatic update checks set to {}", enabled);
}

/// Apply the About-page automatic-download setting to a running Sparkle updater.
pub(crate) fn set_automatic_downloads(enabled: bool) {
    let guard = state().lock().unwrap();
    let Some(current) = guard.as_ref() else {
        return;
    };
    unsafe {
        send_void_bool(
            current.updater,
            sel!(setAutomaticallyDownloadsUpdates:),
            enabled,
        );
    }
    log_debug!("Sparkle automatic update downloads set to {}", enabled);
}

/// Development switch: run one real update check shortly after launch.
///
/// The call is queued on the main run loop rather than made inline: `run()` reaches this point
/// before `NSApplication run`, and `check_for_updates` hands Sparkle a deferred
/// `performSelectorOnMainThread` that is dropped when no run loop is spinning yet (observed: the
/// log stopped at "checkForUpdates selector scheduled" and the check never started). A one-shot
/// timer fires only once the loop is running.
pub(crate) fn schedule_launch_update_check() {
    unsafe {
        let _: *mut AnyObject = msg_send![
            class!(NSTimer),
            scheduledTimerWithTimeInterval: 1.0f64,
            target: launch_update_check_target(),
            selector: sel!(fireLaunchUpdateCheck:),
            userInfo: std::ptr::null::<AnyObject>(),
            repeats: false
        ];
    }
}

/// Development switch: scroll the About page to its end shortly after launch.
///
/// The update card grows below the fold once a prompt renders, so a screenshot of a short
/// settings window shows it only after the page scrolls. Two seconds covers the launch check and
/// the expansion that follows it.
pub(crate) fn schedule_about_scroll() {
    unsafe {
        let _: *mut AnyObject = msg_send![
            class!(NSTimer),
            scheduledTimerWithTimeInterval: 2.0f64,
            target: launch_update_check_target(),
            selector: sel!(fireAboutScroll:),
            userInfo: std::ptr::null::<AnyObject>(),
            repeats: false
        ];
    }
}

extern "C" fn fire_about_scroll(_this: *mut c_void, _cmd: Sel, _timer: *mut AnyObject) {
    crate::callback_guard::void("fire_about_scroll", || {
        crate::settings::scroll_about_page_to_bottom();
    });
}

/// The one-shot timer's target; it holds no state, it only gives the timer a selector to call.
///
/// `msg_send![class, new]` returns a +1 object. The pointer is kept in a process-lifetime
/// `Retained` so it is owned once: storing it as a bare `usize` lost that ownership, and the
/// autorelease pool later released a pointer nothing retained (EXC_BAD_ACCESS in `objc_release`).
unsafe fn launch_update_check_target() -> *mut AnyObject {
    static TARGET: std::sync::OnceLock<crate::ffi::CallbackTarget> = std::sync::OnceLock::new();
    TARGET
        .get_or_init(|| {
            let name = c"OhMyTabLaunchUpdateCheckTarget";
            let superclass = class!(NSObject) as *const _ as *mut AnyObject;
            let cls = objc_allocateClassPair(superclass, name.as_ptr(), 0);
            assert!(
                !cls.is_null(),
                "dynamic class {} could not be allocated; is it registered twice?",
                name.to_string_lossy()
            );
            let types = CString::new("v@:@").unwrap();
            class_addMethod(
                cls,
                sel!(fireLaunchUpdateCheck:),
                fire_launch_update_check as *mut c_void,
                types.as_ptr(),
            );
            class_addMethod(
                cls,
                sel!(fireAboutScroll:),
                fire_about_scroll as *mut c_void,
                types.as_ptr(),
            );
            objc_registerClassPair(cls);
            // +1 from `new`, held by `CallbackTarget` for the process lifetime and never
            // released -- the same ownership `CHECK_LOADING_TIMER_TARGET` uses. Storing the
            // pointer as a bare integer lost that ownership, and the autorelease pool then
            // released an object nothing retained (EXC_BAD_ACCESS in `objc_release`).
            let instance: *mut AnyObject = msg_send![cls, new];
            crate::ffi::CallbackTarget::new(instance)
        })
        .0
}

extern "C" fn fire_launch_update_check(_this: *mut c_void, _cmd: Sel, _timer: *mut AnyObject) {
    crate::callback_guard::void("fire_launch_update_check", || unsafe {
        if !e2e_update_target_is_inline() {
            log_info!(
                "[check-update-on-launch] the About page is not the visible page;                  not checking, so the prompt cannot land in a standalone window"
            );
            return;
        }
        log_info!("[check-update-on-launch] requesting an update check (inline)");
        let updater = state().lock().unwrap().as_ref().map(|c| c.updater);
        match updater {
            Some(u) if !u.is_null() => {
                let can: bool = msg_send![u, canCheckForUpdates];
                let busy: bool = msg_send![u, sessionInProgress];
                log_info!(
                    "[check-update-on-launch] canCheckForUpdates={can} sessionInProgress={busy}"
                );
            }
            _ => log_info!("[check-update-on-launch] no updater instance"),
        }
        if !check_for_updates() {
            log_info!("[check-update-on-launch] the updater refused the check");
        }
    });
}

/// Ask Sparkle to check for updates; the custom user driver presents the update UI.
pub(crate) fn check_for_updates() -> bool {
    // Be defensive for smoke tests or an unusual launch path that invokes the About action
    // before the normal startup sequence has reached updater initialization.
    if state().lock().unwrap().is_none() {
        let automatically_check = crate::config::CONFIG
            .read()
            .map(|cfg| cfg.updates.automatically_check)
            .unwrap_or(true);
        if !initialize(automatically_check) {
            return false;
        }
    }
    let updater = state()
        .lock()
        .unwrap()
        .as_ref()
        .map(|current| current.updater);
    let Some(updater) = updater else {
        return false;
    };
    // Do not invoke Sparkle synchronously from the button action. A feed/network stall must not
    // keep the AppKit event handler on the stack; Sparkle still receives the call on main.
    log_debug!("Sparkle checkForUpdates selector scheduled");
    unsafe {
        let _: () = msg_send![
            updater,
            performSelectorOnMainThread: sel!(checkForUpdates),
            withObject: std::ptr::null::<AnyObject>(),
            waitUntilDone: false
        ];
    }
    true
}

#[cfg(test)]
mod tests {
    use super::{
        focus_window_for_prompt, inline_layout_scale, is_safe_update_info_url, prefers_inline,
        prompt_heading_wrap_width, prompt_install_scale_from, prompt_layout_scale_for,
        prompt_title_box, prompt_title_layout_frame, release_notes_heading_style,
        release_notes_measured_width, render_release_notes_markdown, scale_frame,
        select_release_notes_locale, teardown_closes_standalone, unscale_installed_width,
        update_prompt_kind, updater_delegate_class, RenderTarget, UpdatePromptKind,
        PROMPT_COLUMN_W, PROMPT_COLUMN_X, PROMPT_TITLE_LINE_H, PROMPT_WINDOW_W,
        RELEASE_NOTES_LAYOUT_WIDTH,
    };
    use crate::smoke_verdict::smoke_runner;
    use objc2::runtime::AnyObject;
    use objc2_foundation::{NSPoint, NSRect, NSSize};

    /// The Finder-extension restore hangs off two delegate methods, and an Objective-C method
    /// registered with the wrong encoding fails at call time, not at registration. Pin the full
    /// signatures: three explicit object arguments (updater, item, block) for the install-on-quit
    /// hook, and the platform's own BOOL encoding rather than a hard-coded one.
    #[test]
    fn updater_delegate_registers_the_install_lifecycle_signatures() {
        // objc2 keeps Method::types private; the runtime's own accessor is what a caller will see.
        extern "C" {
            fn method_getTypeEncoding(
                method: *const objc2::runtime::Method,
            ) -> *const std::ffi::c_char;
        }
        let class = updater_delegate_class();
        let class_ref: &objc2::runtime::AnyClass = unsafe { &*(class as *const _) };
        let encoding = |sel: objc2::runtime::Sel| -> String {
            let method = class_ref
                .instance_method(sel)
                .unwrap_or_else(|| panic!("{sel:?} is registered"));
            let raw = unsafe { method_getTypeEncoding(method as *const _) };
            assert!(!raw.is_null(), "{sel:?} has a type encoding");
            let text = unsafe { std::ffi::CStr::from_ptr(raw) }
                .to_string_lossy()
                .into_owned();
            // Old-style encodings carry argument offsets as digits; those are not part of the
            // signature this test pins.
            text.chars().filter(|c| !c.is_ascii_digit()).collect()
        };
        assert_eq!(encoding(objc2::sel!(updater:willInstallUpdate:)), "v@:@@");
        // Three explicit object arguments (updater, appcast item, install block).
        let expected = if cfg!(target_arch = "aarch64") {
            "B@:@@@"
        } else {
            "c@:@@@"
        };
        assert_eq!(
            encoding(objc2::sel!(updater:willInstallUpdateOnQuit:immediateInstallationBlock:)),
            expected
        );
        assert_eq!(encoding(objc2::sel!(updater:didAbortWithError:)), "v@:@@");
    }

    /// Regression guard for the inline About-page release notes. `add_control` scales the layout
    /// frame by the host/window ratio, so `make_release_notes_view` must build and measure the text
    /// view at that installed width rather than at `RELEASE_NOTES_LAYOUT_WIDTH`. The assertions bind
    /// the builder's width helper to `scale_frame`'s result, so reverting the helper to the fixed
    /// Sparkle schedules an automatic install for quit through the updater delegate; the markers
    /// that make the new build announce the update must carry the source, target and migration
    /// source in the right roles. This drives the registered Objective-C selector itself, so a
    /// dropped call or swapped arguments fail here.
    #[test]
    fn the_install_on_quit_callback_records_the_pending_update_notice() {
        use objc2::runtime::Bool;
        unsafe {
            extern "C" fn fake_version_string(
                _this: *mut AnyObject,
                _cmd: objc2::runtime::Sel,
            ) -> *mut AnyObject {
                crate::callback_guard::value(
                    "test_fake_version_string",
                    std::ptr::null_mut(),
                    || crate::ffi::make_nsstring("99999999999999"),
                )
            }
            static ITEM_CLASS: std::sync::OnceLock<crate::ffi::StaticClass> =
                std::sync::OnceLock::new();
            let item_class = crate::ffi::StaticClass::register_once(
                &ITEM_CLASS,
                c"OhMyTabTestAppcastItem",
                || {
                    crate::ffi::build_class(
                        c"OhMyTabTestAppcastItem",
                        objc2::class!(NSObject),
                        |builder| unsafe {
                            builder.add_method::<AnyObject, _>(
                                objc2::sel!(versionString),
                                fake_version_string
                                    as unsafe extern "C" fn(
                                        *mut AnyObject,
                                        objc2::runtime::Sel,
                                    )
                                        -> *mut AnyObject,
                            );
                        },
                    )
                },
            );
            crate::update_notice::clear_update_markers_for_test();
            // The recorded roles from the delegate's point of view: the item names the target build
            // this process is replacing, and the running bundle supplies the source build.
            let item: *mut AnyObject = objc2::msg_send![item_class.0 as *mut AnyObject, alloc];
            let item: *mut AnyObject = objc2::msg_send![item, init];
            assert!(!item.is_null());
            let delegate_class = super::updater_delegate_class();
            let delegate: *mut AnyObject = objc2::msg_send![delegate_class, alloc];
            let delegate: *mut AnyObject = objc2::msg_send![delegate, init];
            assert!(!delegate.is_null());
            let handled: Bool = objc2::msg_send![
                delegate,
                updater: std::ptr::null_mut::<AnyObject>(),
                willInstallUpdateOnQuit: item,
                immediateInstallationBlock: std::ptr::null_mut::<AnyObject>()
            ];
            assert!(!handled.as_bool());
            assert_eq!(
                crate::update_notice::pending_install_marker(),
                crate::ffi::bundle_info_string("CFBundleVersion")
            );
            assert_eq!(
                crate::update_notice::pending_install_target(),
                "99999999999999"
            );
            assert_eq!(
                crate::update_notice::permission_migration_source_version(),
                crate::ffi::bundle_info_string("CFBundleShortVersionString")
            );
            crate::update_notice::clear_update_markers_for_test();
        }
    }

    /// The inline routing rule, all four combinations. Registering the host is not enough: a settings
    /// window that has been built and then closed (or one that was only prewarmed) must not capture update
    /// prompts into a hidden view -- they belong in their own window until the About page is really on
    /// screen. The regression this guards: `render_target` used to look at registration alone.
    #[test]
    fn update_steps_render_inline_only_while_the_about_page_is_on_screen() {
        assert!(prefers_inline(true, true));
        assert!(
            !prefers_inline(true, false),
            "a window showing another page, or a hidden one, must not capture the prompt"
        );
        assert!(!prefers_inline(false, true));
        assert!(!prefers_inline(false, false));
    }

    /// The prompt's layout is measured at the width it will be installed at: a standalone prompt uses the
    /// window's own width (scale 1.0) even when a host view is registered, which is the state the settings
    /// warm-up creates. Measuring it at the host ratio installed a different width than it measured, and the
    /// release-notes document width is derived from this number.
    #[test]
    fn a_standalone_prompt_is_measured_at_its_own_width() {
        assert_eq!(prompt_layout_scale_for(false, 512.0, 640.0), 1.0);
        assert_eq!(prompt_layout_scale_for(false, 0.0, 640.0), 1.0);
        // Inline keeps the host ratio, and a host that is not laid out yet falls back to 1.0 rather than
        // dividing by a zero width.
        assert_eq!(
            prompt_layout_scale_for(true, 512.0, 640.0),
            inline_layout_scale(512.0, 640.0)
        );
        assert_eq!(prompt_layout_scale_for(true, 0.0, 640.0), 1.0);
        assert_ne!(
            prompt_layout_scale_for(false, 512.0, 640.0),
            prompt_layout_scale_for(true, 512.0, 640.0)
        );
    }

    /// The measured title box for a locale's title at one install scale: the authored column
    /// rectangle, the width the text wraps at once installed, and the height the product computes.
    ///
    /// This is the product's own `prompt_title_box`, and the measurement behind it creates no
    /// view: the height comes from an attributed string laid out by TextKit, so the test is safe
    /// on a libtest worker thread. Creating an `NSTextField` here would be the off-main AppKit
    /// access this crate forbids.
    unsafe fn title_box_for(title: &str, layout_scale: f64) -> (NSRect, f64, f64) {
        let layout_w = prompt_title_layout_frame(PROMPT_WINDOW_W, 0.0).size.width;
        prompt_title_box(title, layout_w, layout_scale)
    }

    /// The heading measures at the width that prompt installs it at, for every prompt width.
    ///
    /// The update flow builds 520, 560 and 640pt windows and `add_control` scales each by its own
    /// width. Deriving the scale from one shared constant (640) measured a 560pt window's heading at
    /// 321.6pt while it installs at 367.6pt, so the heading wrapped early and reserved height it
    /// never needed.
    ///
    /// The assertions go through `prompt_heading_wrap_width`, the function the product itself calls,
    /// and compare its answer with the width `add_control` installs. Reverting
    /// `prompt_install_scale` to a shared denominator fails them.
    #[test]
    fn every_prompt_width_measures_its_heading_at_its_installed_width() {
        let host_w = 415.0;
        for window_w in [520.0, 560.0, PROMPT_WINDOW_W] {
            let column_w = window_w - PROMPT_COLUMN_X * 2.0;
            // Standalone: scale is 1.0, so the wrap width is the column itself.
            assert_eq!(
                prompt_heading_wrap_width(
                    window_w,
                    prompt_install_scale_from(false, 0.0, window_w)
                ),
                column_w
            );
            // Inline: the scale the PRODUCT computes must equal the scale add_control installs
            // with, so the heading measures at exactly the width it is drawn at.
            let installed_scale = inline_layout_scale(host_w, window_w);
            let product_scale = prompt_install_scale_from(true, host_w, window_w);
            assert!(
                (product_scale - installed_scale).abs() < 1e-9,
                "window {window_w}: the product scales by {product_scale:.6} but add_control installs at {installed_scale:.6}"
            );
            let installed_width = column_w * installed_scale;
            assert!(
                (prompt_heading_wrap_width(window_w, product_scale) - installed_width).abs() < 0.01,
                "window {window_w}: the heading measures at a width it does not install at"
            );
        }
        // The defect this holds shut: a shared denominator makes the product scale a 560pt
        // window differently from what add_control installs for that same window.
        let wrong = prompt_layout_scale_for(true, host_w, PROMPT_WINDOW_W);
        let right = prompt_install_scale_from(true, host_w, 560.0);
        assert!(
            wrong < right,
            "a shared denominator must under-measure the narrower window: {wrong:.6} vs {right:.6}"
        );
    }
    /// The title is measured at the width it is installed at, not the width it is authored at.
    ///
    /// An inline prompt keeps its height and shrinks its width to the host's ratio. Measuring at
    /// the authored 576pt kept a title that needs two lines at 460.8pt one line tall, and the host
    /// then clipped the second line -- the same truncation this change is for, one layout over.
    #[test]
    fn the_title_is_measured_at_the_width_it_is_installed_at() {
        // A title that fits on one line at full width and needs a second line at 0.8x. Both
        // halves are asserted, so the fixture cannot silently stop exercising the scale.
        let title = "有新的 Oh-My-Tab Development 版本可用！";
        unsafe {
            let (_, wrap_full, h_full) = title_box_for(title, 1.0);
            let (_, wrap_inline, h_inline) = title_box_for(title, 0.8);
            assert!((wrap_full - PROMPT_COLUMN_W).abs() < 0.01);
            assert!(
                (wrap_inline - PROMPT_COLUMN_W * 0.8).abs() < 0.01,
                "an inline title must be measured at the host width"
            );
            assert_eq!(h_full, PROMPT_TITLE_LINE_H, "one line at full width");
            assert!(
                h_inline > PROMPT_TITLE_LINE_H,
                "the same title needs a second line at the host width, and the box must grow for it"
            );
        }
    }

    /// The inverse of the install scale recovers the authored width the fit check tests against.
    #[test]
    fn the_authored_width_is_recovered_from_an_installed_frame() {
        assert!((unscale_installed_width(460.8, 0.8) - 576.0).abs() < 0.01);
        assert_eq!(unscale_installed_width(576.0, 1.0), 576.0);
        // Degenerate scales pass the frame through rather than dividing by zero or going negative.
        for scale in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert_eq!(unscale_installed_width(576.0, scale), 576.0);
        }
    }

    #[test]
    fn the_prompt_title_spans_the_prompt_column() {
        for window_w in [640.0, 512.0] {
            let frame = prompt_title_layout_frame(window_w, 100.0);
            assert_eq!(frame.origin.x, PROMPT_COLUMN_X);
            assert_eq!(frame.size.width, window_w - PROMPT_COLUMN_X * 2.0);
            assert_eq!(frame.size.height, PROMPT_TITLE_LINE_H);
        }
        // The column is the release notes' document width, so the three labels share one edge.
        assert_eq!(PROMPT_COLUMN_W, RELEASE_NOTES_LAYOUT_WIDTH);
        assert_eq!(
            prompt_title_layout_frame(640.0, 0.0).size.width,
            PROMPT_COLUMN_W
        );
    }

    /// The focus request must follow where the prompt was rendered. A prompt rendered standalone while a host
    /// view is registered -- what a settings window that is hidden after the warm-up produces -- must raise
    /// the popup, not the settings window.
    #[test]
    fn a_focus_request_raises_the_window_that_actually_shows_the_prompt() {
        let host = 0x1000usize;
        let popup = 0x2000usize;
        // Rendered standalone (host registered but hidden at render time): the popup holds the prompt.
        assert_eq!(
            focus_window_for_prompt(false, host, popup),
            popup,
            "a standalone prompt must raise its own window, not the settings window"
        );
        // Rendered inline: the settings window holds it, whichever window is visible now.
        assert_eq!(focus_window_for_prompt(true, host, popup), host);
        // Registering the host but never rendering a prompt leaves the flag false: the popup (or nothing).
        assert_eq!(focus_window_for_prompt(false, host, 0), 0);
    }

    /// The teardown must close the window the prompt was rendered in. The leak this guards: a standalone
    /// prompt's window was left open (and its views leaked) because the old code asked whether a host view
    /// was *registered*.
    #[test]
    fn a_standalone_prompt_closes_its_window_even_with_a_registered_host() {
        assert!(teardown_closes_standalone(false, 0x2000));
        assert!(
            !teardown_closes_standalone(true, 0x2000),
            "an inline prompt must be cleared out of the host, not closed as a window"
        );
        assert!(!teardown_closes_standalone(false, 0));
        assert!(!teardown_closes_standalone(true, 0));
    }

    /// layout width fails here.
    #[test]
    fn release_notes_are_measured_at_the_width_the_inline_host_installs() {
        const WINDOW_W: f64 = 640.0;
        let layout_frame = NSRect::new(
            NSPoint::new(32.0, 0.0),
            NSSize::new(RELEASE_NOTES_LAYOUT_WIDTH, 180.0),
        );
        let installed_for = |host_w: f64| {
            let target = RenderTarget {
                host: std::ptr::NonNull::<AnyObject>::dangling().as_ptr(),
                parent: std::ptr::null_mut(),
                width: host_w,
            };
            scale_frame(target, WINDOW_W, layout_frame).size.width
        };
        // 512 is the real About-page host width at the default settings size; the others cover a
        // narrower/wider host and the wide case where the host is not the constraint.
        for host_w in [300.0, 512.0, 536.0, 640.0, 800.0] {
            assert_eq!(
                release_notes_measured_width(inline_layout_scale(host_w, WINDOW_W)).points(),
                installed_for(host_w),
                "release notes measured at a width the host does not install (host {host_w})"
            );
        }
        // The original defect: measuring at the fixed layout width while the default host installs a
        // narrower one. Reverting the helper to the constant makes this fail.
        let default_installed = installed_for(512.0);
        assert!(
            default_installed < RELEASE_NOTES_LAYOUT_WIDTH,
            "the default host must be narrower than the layout width"
        );
        assert_ne!(
            release_notes_measured_width(inline_layout_scale(512.0, WINDOW_W)).points(),
            RELEASE_NOTES_LAYOUT_WIDTH
        );
        // Standalone update windows have no host and are never scaled.
        assert_eq!(
            release_notes_measured_width(1.0).points(),
            RELEASE_NOTES_LAYOUT_WIDTH
        );
    }

    #[test]
    fn update_prompt_matches_sparkle_stage_and_information_only_state() {
        assert_eq!(update_prompt_kind(0, false), UpdatePromptKind::Available);
        assert_eq!(update_prompt_kind(1, false), UpdatePromptKind::Downloaded);
        assert_eq!(update_prompt_kind(2, false), UpdatePromptKind::Installing);
        assert_eq!(update_prompt_kind(99, false), UpdatePromptKind::Available);
        assert_eq!(
            update_prompt_kind(2, true),
            UpdatePromptKind::InformationOnly
        );
    }

    /// Build every custom update prompt state in the real AppKit process. This is GUI-session
    /// dependent and is invoked explicitly through `--smoke-update-prompts`.
    // SMOKE_CELL=M2 -- read by scripts/smoke-runners.sh, which refuses a runner
    // without exactly one declaration. Spawns the app child to lay out the update prompt.
    // SMOKE_DISTURBS=focus
    #[test]
    #[ignore]
    fn update_prompt_button_layout_smoke() {
        smoke_runner!("update_prompt_button_layout_smoke", 1, {
            // The child is the process that ran the assertions, so its recorded verdict is
            // what this parent reports; it never infers one from the exit status.
            crate::smoke_verdict::run_smoke_child(
                "update_prompt_button_layout_smoke",
                &["--smoke-update-prompts"],
            );
        });
    }

    #[test]
    fn information_update_links_only_open_https_urls() {
        assert!(is_safe_update_info_url("https://example.com/release"));
        assert!(is_safe_update_info_url("HTTPS://example.com/release"));
        assert!(!is_safe_update_info_url("http://example.com/release"));
        assert!(!is_safe_update_info_url("file:///tmp/update"));
    }

    #[test]
    fn renders_release_note_blocks_with_real_line_breaks() {
        let document = render_release_notes_markdown(
            "# 0.1.8 Dev\n\n## What's New\n\n- First change\n- Second change",
        );

        assert_eq!(
            document.text,
            "0.1.8 Dev\n\nWhat's New\n\n• First change\n• Second change\n"
        );
        assert_eq!(document.heading_ranges.len(), 2);
        assert_eq!(document.heading_ranges[0].level, 1);
        assert_eq!(document.heading_ranges[1].level, 2);
    }

    #[test]
    fn release_note_heading_levels_use_documented_typography_tokens() {
        assert_eq!(
            release_notes_heading_style(1),
            (
                crate::theme::FONT_SIDEBAR_TITLE,
                crate::theme::FONT_WEIGHT_BOLD
            )
        );
        assert_eq!(
            release_notes_heading_style(2),
            (
                crate::theme::FONT_CONTROL,
                crate::theme::FONT_WEIGHT_SEMIBOLD
            )
        );
    }

    #[test]
    fn selects_requested_locale_from_combined_notes() {
        let source = "<!-- locale: en -->\nEnglish\n<!-- /locale -->\n\n<!-- locale: zh-Hans -->\n简体中文\n<!-- /locale -->";

        assert_eq!(select_release_notes_locale(source, "zh-Hans"), "简体中文");
        assert_eq!(select_release_notes_locale(source, "en"), "English");
    }

    #[test]
    fn falls_back_to_english_then_first_section() {
        let with_english = "<!-- locale: zh-Hans -->\n简体中文\n<!-- /locale -->\n<!-- locale: en -->\nEnglish\n<!-- /locale -->";
        let without_english = "<!-- locale: zh-Hant -->\n繁體中文\n<!-- /locale -->";

        assert_eq!(
            select_release_notes_locale(with_english, "zh-Hant"),
            "English"
        );
        assert_eq!(
            select_release_notes_locale(without_english, "en"),
            "繁體中文"
        );
    }

    #[test]
    fn keeps_legacy_single_language_notes_unchanged() {
        let source = "# Release notes\n\n- One change";
        assert_eq!(select_release_notes_locale(source, "zh-Hans"), source);
    }
}
