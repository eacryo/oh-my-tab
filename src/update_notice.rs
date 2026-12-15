//! Post-install system notification. Sparkle invokes the user driver's
//! `showUpdateInstalledAndRelaunched` on the freshly relaunched instance; this module
//! turns that into a UNUserNotificationCenter local notification (localized title/body).
//! Authorization needs requestAuthorization whose completion handler is an ObjC block --
//! built here as a hand-rolled no-capture global block (isa/flags/invoke/descriptor) to
//! avoid a block2 dependency. The app is usually FRONTMOST right after Sparkle relaunches
//! it, and macOS suppresses banners for the active app, so a willPresent delegate makes
//! the banner show anyway.

// UserNotifications.framework must be force-linked: objc2's class! resolves classes by
// name at runtime, and without this link hint dyld never loads the framework, so the
// class is missing and msg_send!'s pre-send assertion panics ("method not found").
#[link(name = "UserNotifications", kind = "framework")]
extern "C" {}

use objc2::runtime::{AnyObject, Sel};
use objc2::{class, msg_send, sel};
use std::ffi::{c_void, CString};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, Once, OnceLock};

use crate::callback_guard;
use crate::ffi::{
    bundle_info_string, make_nsstring, nsstring_to_rust, objc_msgSend, release_obj, CallbackTarget,
};
use crate::i18n::tf;
use crate::log_debug;

// Block ABI: a no-capture global block needs only isa/flags/reserved/invoke/descriptor.
#[repr(C)]
struct BlockDescriptor {
    reserved: usize,
    size: usize,
}

// BLOCK_IS_GLOBAL (1 << 28): statically allocated, never copied to the heap.
const BLOCK_IS_GLOBAL: i32 = 1 << 28;

extern "C" {
    static _NSConcreteGlobalBlock: c_void;
}

#[repr(C)]
struct AuthCompletionBlock {
    isa: *const c_void,
    flags: i32,
    reserved: i32,
    invoke: unsafe extern "C" fn(*const AuthCompletionBlock, bool, *mut c_void),
    descriptor: *const BlockDescriptor,
}

#[repr(C)]
struct AddCompletionBlock {
    isa: *const c_void,
    flags: i32,
    reserved: i32,
    invoke: unsafe extern "C" fn(*const AddCompletionBlock, *mut c_void),
    descriptor: *const BlockDescriptor,
}

// Global block instances are read-only statics (raw pointers; Sync is declared only so
// they can live in statics).
unsafe impl Sync for AuthCompletionBlock {}
unsafe impl Sync for AddCompletionBlock {}

static AUTH_DESCRIPTOR: BlockDescriptor = BlockDescriptor {
    reserved: 0,
    size: std::mem::size_of::<AuthCompletionBlock>(),
};
static ADD_DESCRIPTOR: BlockDescriptor = BlockDescriptor {
    reserved: 0,
    size: std::mem::size_of::<AddCompletionBlock>(),
};

// Pending (title, body, identifier) consumed by the authorization completion (a global
// block cannot capture, so the handoff goes through this slot).
static PENDING_NOTICE: Mutex<Option<(String, String, String)>> = Mutex::new(None);

// Two fixed identifiers: re-posting the same ID replaces the previous unread notice
// instead of stacking up.
const ID_UPDATE_INSTALLED: &str = "oh-my-tab-update-installed";
const ID_UPDATE_AVAILABLE: &str = "oh-my-tab-update-available";

static DELEGATE_REGISTERED: Once = Once::new();

/// Authorization finished: deliver only when granted; the outcome is logged.
unsafe extern "C" fn auth_completion(
    _block: *const AuthCompletionBlock,
    granted: bool,
    error: *mut c_void,
) {
    callback_guard::void("auth_completion", || {
        if !granted {
            log_debug!("[update-notice] notification authorization denied; skipping");
            *PENDING_NOTICE.lock().unwrap() = None;
            return;
        }
        if !error.is_null() {
            log_debug!(
                "[update-notice] authorization returned an error object despite granted=YES"
            );
        }
        let Some((title, body, identifier)) = PENDING_NOTICE.lock().unwrap().take() else {
            return;
        };
        add_notification_request(&title, &body, &identifier)
    });
}

/// add completion: only logs failures.
unsafe extern "C" fn add_completion(_block: *const AddCompletionBlock, error: *mut c_void) {
    callback_guard::void("add_completion", || {
        if !error.is_null() {
            log_debug!("[update-notice] addNotificationRequest returned an error");
        }
    });
}

static AUTH_BLOCK: AuthCompletionBlock = AuthCompletionBlock {
    isa: std::ptr::addr_of!(_NSConcreteGlobalBlock),
    flags: BLOCK_IS_GLOBAL,
    reserved: 0,
    invoke: auth_completion,
    descriptor: std::ptr::addr_of!(AUTH_DESCRIPTOR),
};

static ADD_BLOCK: AddCompletionBlock = AddCompletionBlock {
    isa: std::ptr::addr_of!(_NSConcreteGlobalBlock),
    flags: BLOCK_IS_GLOBAL,
    reserved: 0,
    invoke: add_completion,
    descriptor: std::ptr::addr_of!(ADD_DESCRIPTOR),
};

/// willPresent presentation options: banner | sound, so the banner shows even frontmost.
const PRESENT_BANNER_SOUND: usize = (1 << 2) | (1 << 1);

/// didReceive: a banner click on the "update available" notification hops to the main
/// thread and opens the About update section in Settings.
unsafe extern "C" fn did_receive_notification_response(
    _this: *mut c_void,
    _cmd: Sel,
    _center: *mut c_void,
    response: *mut c_void,
    completion: *mut c_void,
) {
    callback_guard::void("did_receive_notification_response", || {
        let notification: *mut AnyObject = msg_send![response as *mut AnyObject, notification];
        let request: *mut AnyObject = msg_send![notification, request];
        let identifier: *mut AnyObject = msg_send![request, identifier];
        let ours = make_nsstring(ID_UPDATE_AVAILABLE);
        let matched: bool = msg_send![identifier, isEqualToString: ours];
        release_obj(ours);
        if matched {
            let _: () = msg_send![_this as *mut AnyObject,
                performSelectorOnMainThread: sel!(handleUpdateAvailableClick),
                withObject: std::ptr::null::<AnyObject>(),
                waitUntilDone: false
            ];
        }
        if !completion.is_null() {
            // A zero-argument block: call its invoke slot directly.
            let invoke = *(completion as *const *const c_void).add(2);
            let f: unsafe extern "C" fn(*mut c_void) = std::mem::transmute(invoke);
            f(completion);
        }
    });
}

/// Notification click (main thread): activate the app and run a user-initiated check in
/// the Settings About page.
unsafe extern "C" fn handle_update_available_click(_this: *mut c_void, _cmd: Sel) {
    callback_guard::void("handle_update_available_click", || {
        // Open the settings window's About page with an inline check; show_settings handles
        // activation and raising (NSApplication's activateIgnoringOtherApps: still works on
        // macOS 26, unlike the NSRunningApplication variants).
        crate::settings::open_about_updates();
    });
}

/// UNUserNotificationCenterDelegate.willPresentNotification:withCompletionHandler:.
/// Delegate callback: invokes the passed completion block (invoke sits at the third
/// pointer slot of the block header).
unsafe extern "C" fn will_present_notification(
    _this: *mut c_void,
    _cmd: Sel,
    _center: *mut c_void,
    _notification: *mut c_void,
    completion: *mut c_void,
) {
    callback_guard::void("will_present_notification", || {
        if completion.is_null() {
            return;
        }
        // The selector carries THREE explicit arguments (center, notification, completion handler), so
        // the callback must take all three: with only two, `completion` received the *notification*
        // object and the hand-rolled invoke below called into it, which is what crashed with SIGBUS
        // (2026-10-08). `--smoke-settings-layout` sends this selector with all three arguments and a
        // real block, so an arity slip fails there instead of in the field.
        // Logged because this callback only runs while the app is frontmost -- the one case the other
        // evidence (the banner captured with another app frontmost) cannot cover.
        log_debug!("[update-notice] willPresent: banner requested");
        let block: &block2::Block<dyn Fn(usize)> =
            unsafe { &*(completion as *const block2::Block<dyn Fn(usize)>) };
        block.call((PRESENT_BANNER_SOUND,));
    });
}

/// Smoke check (tier A, `--smoke-settings-layout`): send the delegate the exact
/// `userNotificationCenter:willPresentNotification:withCompletionHandler:` message, with all three
/// arguments and a real block, and require that block to be invoked with the banner options.
///
/// The counter-example this exists for: a callback declared one argument short reads the
/// *notification* as the completion handler and crashes when it calls it -- the failure that reached
/// the field on 2026-10-08. Nothing else catches it, because the selector only fires for a real
/// notification.
pub(crate) unsafe fn will_present_smoke_check() -> bool {
    static CALLED: AtomicBool = AtomicBool::new(false);
    static OPTIONS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    let delegate = ensure_delegate_registered();
    if delegate.is_null() {
        return false;
    }
    // The center is only handed back to the callback, which ignores it (see
    // `will_present_notification`), so this check takes a null one instead of asking
    // `+[UNUserNotificationCenter currentNotificationCenter]`: that call raises
    // `NSInternalInconsistencyException` ("bundleProxyForCurrentProcess is nil") when the process
    // was launched from a bare executable rather than a bundle -- which is exactly how the tier-A
    // smokes launch this binary. The argument slots and the completion block are what this check
    // is for, and they are identical with a null center.
    let center: *mut AnyObject = std::ptr::null_mut();
    // The callback ignores the notification object, so the request stands in for it: what has to be
    // proven is that the three arguments arrive in the right slots and the block is called.
    let content: *mut AnyObject = msg_send![class!(UNMutableNotificationContent), new];
    let identifier = make_nsstring(ID_CLIPBOARD_STORAGE);
    let request: *mut AnyObject = msg_send![
        class!(UNNotificationRequest),
        requestWithIdentifier: identifier,
        content: content,
        trigger: std::ptr::null::<AnyObject>()
    ];
    release_obj(identifier);
    release_obj(content);
    if request.is_null() {
        return false;
    }

    let handler: block2::RcBlock<dyn Fn(usize)> = block2::RcBlock::new(|options: usize| {
        OPTIONS.store(options, Ordering::SeqCst);
        CALLED.store(true, Ordering::SeqCst);
    });
    let _: () = msg_send![
        delegate,
        userNotificationCenter: center,
        willPresentNotification: request,
        withCompletionHandler: &*handler
    ];
    CALLED.load(Ordering::SeqCst) && OPTIONS.load(Ordering::SeqCst) == PRESENT_BANNER_SOUND
}

/// Register the delegate class/instance once (center.delegate is weak, so the instance
/// must outlive the call).
unsafe fn ensure_delegate_registered() -> *mut AnyObject {
    static DELEGATE: OnceLock<CallbackTarget> = OnceLock::new();
    DELEGATE_REGISTERED.call_once(|| {
        let name = std::ffi::CString::new("OhMyTabUpdateNoticeDelegate").unwrap();
        let superclass = class!(NSObject) as *const _ as *mut AnyObject;
        let cls = crate::ffi::objc_allocateClassPair(superclass, name.as_ptr(), 0);
        // Block parameters are encoded as objects ('@') in method signatures.
        let will_present_types = std::ffi::CString::new("v@:@@@").unwrap();
        // The delegate selector must include the "userNotificationCenter:" prefix; a
        // missing prefix silently never fires and the frontmost banner is suppressed.
        crate::ffi::class_addMethod(
            cls,
            sel!(userNotificationCenter:willPresentNotification:withCompletionHandler:),
            will_present_notification as *mut c_void,
            will_present_types.as_ptr(),
        );
        let did_receive_types = std::ffi::CString::new("v@:@@@").unwrap();
        crate::ffi::class_addMethod(
            cls,
            sel!(userNotificationCenter:didReceiveNotificationResponse:withCompletionHandler:),
            did_receive_notification_response as *mut c_void,
            did_receive_types.as_ptr(),
        );
        // Main-thread trampoline for notification clicks (Sparkle is main-thread only).
        // This selector takes no arguments; the `withObject:` belongs to the
        // performSelector API and is not an argument to the target selector.
        let click_types = std::ffi::CString::new("v@:").unwrap();
        crate::ffi::class_addMethod(
            cls,
            sel!(handleUpdateAvailableClick),
            handle_update_available_click as *mut c_void,
            click_types.as_ptr(),
        );
        crate::ffi::objc_registerClassPair(cls);
        let obj: *mut AnyObject = msg_send![cls as *const AnyObject, new];
        let _ = DELEGATE.set(CallbackTarget::new(obj));
    });
    DELEGATE.get().map(|p| p.0).unwrap_or(std::ptr::null_mut())
}

/// Build content + request and deliver (called once authorization is granted).
unsafe fn add_notification_request(title: &str, body: &str, identifier: &str) {
    let center: *mut AnyObject =
        msg_send![class!(UNUserNotificationCenter), currentNotificationCenter];
    if center.is_null() {
        return;
    }
    let pool: *mut AnyObject = msg_send![class!(NSAutoreleasePool), new];

    let content: *mut AnyObject = msg_send![class!(UNMutableNotificationContent), alloc];
    let content: *mut AnyObject = msg_send![content, init];
    let title_ns = make_nsstring(title);
    let body_ns = make_nsstring(body);
    let _: () = msg_send![content, setTitle: title_ns];
    let _: () = msg_send![content, setBody: body_ns];
    let sound: *mut AnyObject = msg_send![class!(UNNotificationSound), defaultSound];
    let _: () = msg_send![content, setSound: sound];

    let id_ns = make_nsstring(identifier);
    let request: *mut AnyObject = msg_send![class!(UNNotificationRequest),
        requestWithIdentifier: id_ns,
        content: content,
        trigger: std::ptr::null::<AnyObject>()
    ];
    // Block-taking sends go through a hand-transmuted objc_msgSend: objc2's pre-send
    // assertion demands the '@?' encoding for block args and rejects raw pointers; the
    // global block itself is a valid block, so the concrete-signature call is safe.
    type AddNotificationFn =
        unsafe extern "C" fn(*mut AnyObject, Sel, *mut AnyObject, *const AddCompletionBlock);
    let send: AddNotificationFn = std::mem::transmute(objc_msgSend as *const ());
    send(
        center,
        sel!(addNotificationRequest:withCompletionHandler:),
        request,
        std::ptr::addr_of!(ADD_BLOCK),
    );

    release_obj(title_ns);
    release_obj(body_ns);
    release_obj(id_ns);
    let _: () = msg_send![pool, drain];
    log_debug!("[update-notice] notification delivered: {}", identifier);
}

// Sparkle only invokes showUpdateInstalledAndRelaunched while the updater process is
// still alive -- the old instance is long gone during automatic installs. So instead of
// that callback, the old instance writes a marker when installation starts and the new
// instance announces the update at startup.

/// The pre-0.3.3 marker; older builds read only this key with the source-build rule, so writes
/// must not use it: an older build launching after the install was scheduled would otherwise
/// mistake any newer build for its own update. Read-only for markers written by those builds.
const LEGACY_PENDING_MARKER_KEY: &str = "update_notice_pending_from_version";
const PENDING_MARKER_KEY: &str = "update_notice_pending_install_from";
const PENDING_TARGET_MARKER_KEY: &str = "update_notice_pending_install_target";
const PERMISSION_MIGRATION_SOURCE_VERSION_KEY: &str = "permission_migration_source_version";

unsafe fn defaults_set_string(key: &str, value: &str) {
    let defaults: *mut AnyObject = msg_send![class!(NSUserDefaults), standardUserDefaults];
    let key_ns = make_nsstring(key);
    let val_ns = make_nsstring(value);
    let _: () = msg_send![defaults, setObject: val_ns, forKey: key_ns];
    release_obj(val_ns);
    release_obj(key_ns);
}

unsafe fn defaults_get_string(key: &str) -> String {
    let defaults: *mut AnyObject = msg_send![class!(NSUserDefaults), standardUserDefaults];
    let key_ns = make_nsstring(key);
    let value: *mut AnyObject = msg_send![defaults, stringForKey: key_ns];
    release_obj(key_ns);
    nsstring_to_rust(value)
}

unsafe fn defaults_remove(key: &str) {
    let defaults: *mut AnyObject = msg_send![class!(NSUserDefaults), standardUserDefaults];
    let key_ns = make_nsstring(key);
    let _: () = msg_send![defaults, removeObjectForKey: key_ns];
    release_obj(key_ns);
}

/// Announce-prep: the old instance records its CURRENT build version and the build the scheduled
/// install targets when installation starts or is scheduled for quit.
pub(crate) fn mark_install_started(from_version: &str, target_build: &str) {
    unsafe {
        defaults_set_string(PENDING_MARKER_KEY, from_version);
        defaults_set_string(PENDING_TARGET_MARKER_KEY, target_build);
    }
    log_debug!(
        "[update-notice] install started; pending marker set (from {}, target {})",
        from_version,
        target_build
    );
}

/// Whether a pending marker belongs to the build that just started: the build must have moved off
/// the recorded source, and when the marker names the build the install targeted, the running build
/// must be that one. A different build arrived some other way (a manual download or a reinstall),
/// so its update was not this install's result. A marker without a target is from an older
/// version and keeps the original source-only rule.
fn pending_notice_belongs_to_build(
    from_build: &str,
    target_build: &str,
    current_build: &str,
) -> bool {
    if from_build.is_empty() || current_build.is_empty() || current_build == from_build {
        return false;
    }
    target_build.is_empty() || target_build == current_build
}

/// Preserve the semantic version that Sparkle is replacing so 0.2.3 can target the TCC
/// permission-recovery copy to users migrating from the two affected releases.
pub(crate) fn mark_permission_migration_source(from_version: &str) {
    unsafe { defaults_set_string(PERMISSION_MIGRATION_SOURCE_VERSION_KEY, from_version) };
    log_debug!(
        "[permission-migration] update source version recorded: {}",
        from_version
    );
}

/// Whether this install is 0.2.3 upgraded through Sparkle from 0.2.1 or 0.2.2.
pub(crate) fn needs_permission_migration_copy() -> bool {
    let current_version = unsafe { bundle_info_string("CFBundleShortVersionString") };
    if current_version != "0.2.3" {
        return false;
    }
    matches!(
        unsafe { defaults_get_string(PERMISSION_MIGRATION_SOURCE_VERSION_KEY) }.as_str(),
        "0.2.1" | "0.2.2"
    )
}

/// Whether this launch continues a completed Sparkle in-place update: set by `check_pending` when
/// the pending marker matched a changed build. The first-run guide asks for it, because an update
/// is not an install and must not re-open the guide.
static JUST_UPDATED: AtomicBool = AtomicBool::new(false);

/// Whether the running build is the result of a Sparkle update (see `JUST_UPDATED`).
pub(crate) fn just_updated_via_sparkle() -> bool {
    JUST_UPDATED.load(Ordering::Relaxed)
}

/// Test-only read of the pending marker without consuming it.
#[cfg(test)]
pub(crate) fn pending_install_marker() -> String {
    unsafe { defaults_get_string(PENDING_MARKER_KEY) }
}

/// Test-only read of the scheduled target build without consuming it.
#[cfg(test)]
pub(crate) fn pending_install_target() -> String {
    unsafe { defaults_get_string(PENDING_TARGET_MARKER_KEY) }
}

/// Test-only read of the migration source version without consuming it.
#[cfg(test)]
pub(crate) fn permission_migration_source_version() -> String {
    unsafe { defaults_get_string(PERMISSION_MIGRATION_SOURCE_VERSION_KEY) }
}

/// Test cleanup: drop all markers a test wrote.
#[cfg(test)]
pub(crate) fn clear_update_markers_for_test() {
    unsafe {
        defaults_remove(PENDING_MARKER_KEY);
        defaults_remove(PENDING_TARGET_MARKER_KEY);
        defaults_remove(LEGACY_PENDING_MARKER_KEY);
        defaults_remove(PERMISSION_MIGRATION_SOURCE_VERSION_KEY);
    }
}

/// At startup, announce the update when the marker exists AND the build version changed;
/// the marker is always consumed.
pub(crate) fn check_pending() {
    let bundle_id = unsafe { bundle_info_string("CFBundleIdentifier") };
    if bundle_id.is_empty() {
        return;
    }
    let mut from_version = unsafe { defaults_get_string(PENDING_MARKER_KEY) };
    let mut target_build = unsafe { defaults_get_string(PENDING_TARGET_MARKER_KEY) };
    if from_version.is_empty() {
        // A marker written by an older build: it has no target and keeps the source-only rule.
        from_version = unsafe { defaults_get_string(LEGACY_PENDING_MARKER_KEY) };
        target_build.clear();
    }
    if from_version.is_empty() {
        return;
    }
    unsafe {
        defaults_remove(PENDING_MARKER_KEY);
        defaults_remove(PENDING_TARGET_MARKER_KEY);
        defaults_remove(LEGACY_PENDING_MARKER_KEY);
    }
    // The timestamped CFBundleVersion only proves a new build actually arrived; the version
    // shown to the user comes from CFBundleShortVersionString (e.g. 0.1.9) instead of the build.
    let current_build = unsafe { bundle_info_string("CFBundleVersion") };
    if !pending_notice_belongs_to_build(&from_version, &target_build, &current_build) {
        // Install aborted, version unchanged, or a build other than the scheduled one arrived:
        // consume the marker quietly.
        log_debug!(
            "[update-notice] pending marker consumed without a matching build change (from {}, target {}, running {})",
            from_version,
            target_build,
            current_build
        );
        return;
    }
    let app = unsafe {
        let display = bundle_info_string("CFBundleDisplayName");
        if display.is_empty() {
            bundle_info_string("CFBundleName")
        } else {
            display
        }
    };
    let shown_version = unsafe {
        let short = bundle_info_string("CFBundleShortVersionString");
        if short.is_empty() {
            current_build.clone()
        } else {
            short
        }
    };
    log_debug!(
        "[update-notice] pending marker matched: {} -> {} (build {}), posting",
        from_version,
        shown_version,
        current_build
    );
    JUST_UPDATED.store(true, Ordering::Relaxed);
    post_update_installed(&app, &shown_version);
}

/// Post the "updated" notification (bundled apps only; the first run shows the one-time
/// system authorization prompt).
/// Notify the user when a scheduled background check finds a new version; clicking the
/// banner opens the update window via the delegate.
pub(crate) fn post_update_available(app: &str, version: &str) {
    let bundle_id = unsafe { bundle_info_string("CFBundleIdentifier") };
    if bundle_id.is_empty() || version.is_empty() {
        return;
    }
    let title = tf("settings.update_available_notify_title", &[("app", app)]);
    let body = tf(
        "settings.update_available_notify_body",
        &[("version", version)],
    );
    unsafe { authorize_then_add(&title, &body, ID_UPDATE_AVAILABLE, true) };
}

/// Post one local notification through the same channel the update notices use: authorization is
/// requested on first use (one system prompt), the delegate's `willPresent` makes the banner show
/// even while this app is frontmost, and a fixed `identifier` replaces the previous unread banner
/// instead of stacking. Used by the clipboard storage failures, which the user must hear about even
/// if they never open the clipboard panel.
pub(crate) fn post_local_notice(identifier: &str, title: &str, body: &str) {
    unsafe { authorize_then_add(title, body, identifier, true) };
}

/// The shared tail: bail out when the framework or the bundle id is missing, install the delegate
/// (frontmost banners), stash the notice for the authorization completion, and ask for
/// authorization.
unsafe fn authorize_then_add(title: &str, body: &str, identifier: &str, install_delegate: bool) {
    let bundle_id = bundle_info_string("CFBundleIdentifier");
    if bundle_id.is_empty() {
        return;
    }
    if objc2::runtime::AnyClass::get(&CString::new("UNUserNotificationCenter").unwrap()).is_none() {
        log_debug!("[update-notice] UNUserNotificationCenter class unavailable; skipping");
        return;
    }
    let center: *mut AnyObject =
        msg_send![class!(UNUserNotificationCenter), currentNotificationCenter];
    if center.is_null() {
        return;
    }
    if install_delegate {
        let delegate = ensure_delegate_registered();
        if !delegate.is_null() {
            let _: () = msg_send![center, setDelegate: delegate];
        }
    }
    *PENDING_NOTICE.lock().unwrap() =
        Some((title.to_string(), body.to_string(), identifier.to_string()));
    type RequestAuthFn =
        unsafe extern "C" fn(*mut AnyObject, Sel, usize, *const AuthCompletionBlock);
    let send: RequestAuthFn = std::mem::transmute(objc_msgSend as *const ());
    send(
        center,
        sel!(requestAuthorizationWithOptions:completionHandler:),
        3,
        std::ptr::addr_of!(AUTH_BLOCK),
    );
}

/// The identifier of the clipboard storage banner: one fixed id, so a later failure notice replaces
/// an unread earlier one instead of stacking banners.
pub(crate) const ID_CLIPBOARD_STORAGE: &str = "oh-my-tab-clipboard-storage";

/// Post the "updated" notification (bundled apps only; the first run shows the one-time
/// system authorization prompt).
pub(crate) fn post_update_installed(app: &str, version: &str) {
    // UNUserNotificationCenter raises when the bundle id is missing (raw cargo run);
    // guard before touching it.
    let bundle_id = unsafe { bundle_info_string("CFBundleIdentifier") };
    if bundle_id.is_empty() {
        log_debug!("[update-notice] no bundle id; skipping update notification");
        return;
    }
    // Framework guard: objc2's assertion panics when the class is absent (framework not
    // loaded); degrade gracefully instead.
    let uncenter_cname = std::ffi::CString::new("UNUserNotificationCenter").unwrap();
    if objc2::runtime::AnyClass::get(&uncenter_cname).is_none() {
        log_debug!("[update-notice] UNUserNotificationCenter class unavailable; skipping");
        return;
    }
    if version.is_empty() {
        return;
    }
    let title = tf("settings.update_installed_notify_title", &[("app", app)]);
    let body = tf(
        "settings.update_installed_notify_body",
        &[("version", version)],
    );

    unsafe {
        let center: *mut AnyObject =
            msg_send![class!(UNUserNotificationCenter), currentNotificationCenter];
        if center.is_null() {
            log_debug!("[update-notice] UNUserNotificationCenter unavailable");
            return;
        }
        let delegate = ensure_delegate_registered();
        if !delegate.is_null() {
            let _: () = msg_send![center, setDelegate: delegate];
        }
        *PENDING_NOTICE.lock().unwrap() = Some((title, body, ID_UPDATE_INSTALLED.to_string()));
        // alert|sound; the system prompts once, then the callback runs immediately.
        type RequestAuthFn =
            unsafe extern "C" fn(*mut AnyObject, Sel, usize, *const AuthCompletionBlock);
        let send: RequestAuthFn = std::mem::transmute(objc_msgSend as *const ());
        send(
            center,
            sel!(requestAuthorizationWithOptions:completionHandler:),
            3,
            std::ptr::addr_of!(AUTH_BLOCK),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::pending_notice_belongs_to_build;

    #[test]
    fn a_pending_notice_only_matches_the_build_the_install_targeted() {
        assert!(pending_notice_belongs_to_build("A", "B", "B"));
        assert!(!pending_notice_belongs_to_build("A", "B", "A"));
        assert!(!pending_notice_belongs_to_build("A", "B", "C"));
        assert!(!pending_notice_belongs_to_build("A", "B", ""));
        assert!(!pending_notice_belongs_to_build("", "B", "B"));
        // Older markers carry no target and keep the original source-only rule.
        assert!(pending_notice_belongs_to_build("A", "", "B"));
        assert!(!pending_notice_belongs_to_build("A", "", "A"));
    }
}
