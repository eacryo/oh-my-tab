//! Extension-side state and the distributed-notification link to the main app.
//!
//! The extension never reads the config: it caches the last menu model the app pushed and asks for
//! a fresh one when it starts or when the cache has gone stale. A click is reported to the app,
//! which re-validates it against the live config before doing anything.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use finder_protocol::{
    decode, encode, AppToExt, ClickRefusal, ClickTemplate, ExtToApp, MenuModel, Trigger,
    PROTOCOL_VERSION,
};
use objc2::runtime::{AnyObject, Sel};
use objc2::{class, msg_send, sel};

use crate::ffi::{log, nsstring, nsstring_to_rust};

/// How long the cached model is trusted without a message from the app. The extension syncs every
/// few seconds, so this only expires when the app died.
const MODEL_TTL: Duration = Duration::from_secs(45);
const SYNC_INTERVAL: Duration = Duration::from_secs(10);

struct Shared {
    host_bundle_id: String,
    /// The app instance whose model is cached. A click carries it so the app can reject a menu
    /// built by an earlier process; a sync carries it so the app knows to resend after a restart.
    host_instance: Mutex<String>,
    model: Mutex<Option<MenuModel>>,
    last_state: Mutex<Instant>,
    model_version: AtomicU64,
    request_counter: AtomicU64,
}

static SHARED: OnceLock<Shared> = OnceLock::new();
/// The observer object, kept for the process lifetime. The sync thread also uses it as the target
/// that hops onto the main thread for the orphaned-host revert.
static OBSERVER: AtomicUsize = AtomicUsize::new(0);

/// The host bundle id is written into the appex Info.plist when the bundle is assembled, so the
/// dev and release channels never share a notification channel.
pub(crate) fn install() {
    let Some(host_bundle_id) = host_bundle_id() else {
        log("no OMTHostBundleIdentifier in Info.plist; extension disabled");
        return;
    };
    let shared = SHARED.get_or_init(|| Shared {
        host_bundle_id: host_bundle_id.clone(),
        host_instance: Mutex::new(String::new()),
        model: Mutex::new(None),
        last_state: Mutex::new(Instant::now()),
        model_version: AtomicU64::new(0),
        request_counter: AtomicU64::new(0),
    });
    let _ = shared;
    unsafe {
        register_observer(&host_bundle_id);
    }
    // The app may already be running: ask for its model, and keep asking so a restarted app is
    // noticed without a Finder restart.
    std::thread::spawn(|| loop {
        std::thread::sleep(SYNC_INTERVAL);
        // Foundation objects created on this thread (the notification name and payload strings)
        // are autoreleased; without a pool of its own this thread never drains them.
        unsafe {
            let pool: *mut AnyObject = msg_send![class!(NSAutoreleasePool), new];
            send_sync();
            let _: () = msg_send![pool, drain];
        }
        schedule_roots_revert_if_orphaned();
    });
    send_sync();
}

/// The app has been silent for a whole model TTL: it is gone (crashed, or force quit), so the
/// menus it built are dead and the volumes it made this extension monitor must get their Finder
/// icons back. Finder's controller is not safe off the main thread, so the revert is scheduled
/// there; it is a no-op once the applied set is the boot volume again, which is also why a resumed
/// app's next answer re-installs its set (same version, real paths).
fn schedule_roots_revert_if_orphaned() {
    if !host_is_orphaned() || !crate::roots::applied_covers_volumes() {
        return;
    }
    let observer = OBSERVER.load(Ordering::SeqCst) as *mut AnyObject;
    if observer.is_null() {
        return;
    }
    unsafe {
        let _: () = msg_send![
            observer,
            performSelectorOnMainThread: sel!(rootsRevertOnMain:),
            withObject: std::ptr::null_mut::<AnyObject>(),
            waitUntilDone: false
        ];
    }
}

/// Whether no app message has arrived for a whole model TTL.
///
/// Read again on the main thread before a scheduled revert runs: a State that arrived while the
/// hop was queued refreshes liveness, and reverting then would remove coverage the app just asked
/// for.
fn host_is_orphaned() -> bool {
    let Some(shared) = shared() else {
        return false;
    };
    let seen = *shared
        .last_state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    model_is_stale(seen.elapsed(), MODEL_TTL)
}

fn host_bundle_id() -> Option<String> {
    unsafe {
        let bundle: *mut AnyObject = msg_send![class!(NSBundle), mainBundle];
        if bundle.is_null() {
            return None;
        }
        let key = nsstring("OMTHostBundleIdentifier");
        let value: *mut AnyObject = msg_send![bundle, objectForInfoDictionaryKey: key];
        if value.is_null() {
            return None;
        }
        let bundle_id = nsstring_to_rust(value);
        (!bundle_id.is_empty()).then_some(bundle_id)
    }
}

fn shared() -> Option<&'static Shared> {
    SHARED.get()
}

fn send_sync() {
    let Some(shared) = shared() else {
        return;
    };
    // One consistent read: the version, the volume count and the report describe the same applied
    // set, so a set installed while this message is being posted is not marked as reported.
    let snapshot = crate::roots::sync_snapshot();
    let model_instance = shared
        .host_instance
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    // The report belongs to the launch that applied the set. If that is not the launch this
    // heartbeat speaks for (a restart landed between the two reads), this beat carries liveness
    // only: labelling one launch's set with another launch's identity is exactly how a restart was
    // mistaken for "already in sync" and skipped a resend.
    let roots_match_host = snapshot.owner.is_empty() || snapshot.owner == model_instance;
    let report = if roots_match_host {
        snapshot.report.clone()
    } else {
        None
    };
    let roots_version = if roots_match_host {
        snapshot.version
    } else {
        None
    };
    let roots_volumes = if roots_match_host {
        snapshot.volumes
    } else {
        0
    };
    let model_version = shared.model_version.load(Ordering::SeqCst);
    let message = ExtToApp::Sync {
        protocol_version: PROTOCOL_VERSION,
        host_bundle_id: shared.host_bundle_id.clone(),
        host_instance: model_instance.clone(),
        model_version,
        applied_roots_version: roots_version,
        applied_roots_volumes: roots_volumes,
        // Only when it changed: the app only needs the transition, and the paths themselves have
        // no business on the wire every ten seconds.
        applied_roots: report.clone(),
    };
    match post(&shared.host_bundle_id, &message) {
        Posted::Ok => {
            if let Some(report) = &report {
                crate::roots::mark_reported_set(&snapshot.owner, report);
            }
        }
        // A report that does not fit must not take the heartbeat with it: send the liveness part
        // alone, leave the report unmarked, and try again on the next tick.
        Posted::TooLarge if report.is_some() => {
            // Same snapshot, same identity, same "already checked" decision: re-reading any of them
            // here is how the fallback path could label one launch's set with another's.
            let light = ExtToApp::Sync {
                protocol_version: PROTOCOL_VERSION,
                host_bundle_id: shared.host_bundle_id.clone(),
                host_instance: model_instance,
                model_version,
                applied_roots_version: roots_version,
                applied_roots_volumes: roots_volumes,
                applied_roots: None,
            };
            post(&shared.host_bundle_id, &light);
        }
        _ => {}
    }
}

/// The model to render, or None when the app is gone.
///
/// Takes the whole `Trigger`, not just its `Context`: a toolbar click also reports `Items`, but its
/// selection comes from a different place, and the single/multiple items must not appear there on
/// the strength of a stale item selection.
pub(crate) fn model(trigger: Trigger) -> Option<MenuModel> {
    let shared = shared()?;
    let fresh = *shared
        .last_state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if model_is_stale(fresh.elapsed(), MODEL_TTL) {
        return None;
    }
    let model = shared
        .model
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()?;
    let selection = unsafe { self::selection(trigger) };
    let filtered = finder_protocol::filter_model(&model, trigger.context(), selection);
    (!filtered.items.is_empty()).then_some(filtered)
}

/// Report a click. The app resolves the selection paths; a spoofed message cannot name an action
/// the config does not enable.
///
/// When the click cannot be delivered — because it does not fit one notification, or because an
/// item could not be turned into a path — a small `ClickRefused` is posted instead. A click that
/// vanished without a word is the one outcome the user cannot tell apart from a broken menu.
pub(crate) fn send_click(template: ClickTemplate) {
    let Some(shared) = shared() else {
        return;
    };
    // The same source the menu was filtered from, read again: a selection that changed while the
    // menu was open is the app's to re-validate, but a path that cannot be produced is not.
    let urls = unsafe { picked_urls(template.trigger) };
    let count = urls.len();
    let paths = unsafe { paths_from(&urls) };
    if paths.len() != count {
        log(&format!(
            "click refused: {count} item(s), only {} had a path",
            paths.len()
        ));
        post_refusal(shared, &template, count, ClickRefusal::IncompletePaths);
        return;
    }
    let request = format!(
        "{}-{}",
        std::process::id(),
        shared.request_counter.fetch_add(1, Ordering::SeqCst)
    );
    let message = ExtToApp::Click {
        protocol_version: PROTOCOL_VERSION,
        host_bundle_id: shared.host_bundle_id.clone(),
        // The template's own identity, not the cache's: a menu built by an earlier app process
        // must be reported as such so the app can reject it.
        host_instance: template.host_instance.clone(),
        model_version: template.model_version,
        request_id: request,
        action: template.action.clone(),
        paths,
        trigger: template.trigger,
    };
    match post(&shared.host_bundle_id, &message) {
        Posted::Ok => {}
        Posted::TooLarge => {
            log(&format!("click refused: too large ({count} item(s))"));
            post_refusal(shared, &template, count, ClickRefusal::TooLarge);
        }
        // The notification centre itself is unavailable; a refusal would not arrive either, so
        // nothing claims the click was too large.
        Posted::Unavailable => log("click could not be posted: no notification centre"),
    }
}

/// Report a click the extension could not send. Carries the template's identity so the app drops a
/// refusal from a menu built by an earlier process, exactly like a click.
fn post_refusal(shared: &Shared, template: &ClickTemplate, count: usize, reason: ClickRefusal) {
    let message = ExtToApp::ClickRefused {
        protocol_version: PROTOCOL_VERSION,
        host_bundle_id: shared.host_bundle_id.clone(),
        host_instance: template.host_instance.clone(),
        action: template.action.clone(),
        count,
        reason,
    };
    if !matches!(post(&shared.host_bundle_id, &message), Posted::Ok) {
        log("the refusal itself could not be posted");
    }
}

/// What the extension can tell about the selection for menu filtering.
///
/// Stats AT MOST ONE item. A `SingleRegularFile` item is the only one that asks, and it is hidden
/// for every other count, so a filesystem query per selected item on each menu open would cost
/// without deciding anything. Whether the items of a multiple selection can be hashed is decided
/// by the app at click time, where the answer is needed and a slow volume cannot hold up Finder's
/// menu.
///
/// Uses `NSURLIsRegularFileKey`, not the negation of `isDirectory`: a FIFO or a device is also
/// "not a directory", and reading one would block the hashing thread forever.
pub(crate) unsafe fn selection(trigger: Trigger) -> finder_protocol::Selection {
    let urls = picked_urls(trigger);
    let count = urls.len();
    if count != 1 {
        return finder_protocol::Selection {
            count,
            regular_file: false,
        };
    }
    finder_protocol::Selection {
        count,
        regular_file: is_regular_file(urls[0]),
    }
}

/// Whether one URL is a regular file. False when it is not, or when the query fails (an unreadable
/// volume, a sandbox refusal): hiding an item is better than guessing it applies.
unsafe fn is_regular_file(url: *mut AnyObject) -> bool {
    let key = nsstring("NSURLIsRegularFileKey");
    let keys: *mut AnyObject = msg_send![class!(NSArray), arrayWithObject: key];
    let values: *mut AnyObject = msg_send![
        url,
        resourceValuesForKeys: keys,
        error: std::ptr::null_mut::<*mut AnyObject>()
    ];
    if values.is_null() {
        return false;
    }
    let number: *mut AnyObject = msg_send![values, objectForKey: nsstring("NSURLIsRegularFileKey")];
    !number.is_null() && msg_send![number, boolValue]
}

/// The URLs a menu build and a click both work from.
///
/// This is the single source for "what is selected": the Items menu filters and its click both use
/// `selectedItemURLs`, while a container, sidebar or toolbar menu filters and acts on `targetedURL`
/// only. Reading them differently once made the menu show an item for one selection shape and then
/// send another; keeping one function is what makes the two agree.
unsafe fn picked_urls(trigger: Trigger) -> Vec<*mut AnyObject> {
    let controller: *mut AnyObject = msg_send![class!(FIFinderSyncController), defaultController];
    if controller.is_null() {
        return Vec::new();
    }
    let mut urls: *mut AnyObject = std::ptr::null_mut();
    if trigger == Trigger::Items {
        urls = msg_send![controller, selectedItemURLs];
    }
    if urls.is_null() {
        urls = msg_send![controller, targetedURL];
    }
    if urls.is_null() {
        return Vec::new();
    }
    // selectedItemURLs is an NSArray; targetedURL is a single NSURL.
    let is_array: bool = msg_send![urls, isKindOfClass: class!(NSArray)];
    if !is_array {
        return vec![urls];
    }
    let count: usize = msg_send![urls, count];
    let mut out = Vec::with_capacity(count);
    for index in 0..count {
        let url: *mut AnyObject = msg_send![urls, objectAtIndex: index];
        if !url.is_null() {
            out.push(url);
        }
    }
    out
}

/// The paths of `urls`, dropping any URL that has none. The caller compares the length against the
/// URL count: a dropped item is reported as a refused click rather than silently copied around.
unsafe fn paths_from(urls: &[*mut AnyObject]) -> Vec<String> {
    let mut paths = Vec::with_capacity(urls.len());
    for url in urls {
        if url.is_null() {
            continue;
        }
        let path: *mut AnyObject = msg_send![*url, path];
        let path = nsstring_to_rust(path);
        if !path.is_empty() {
            paths.push(path);
        }
    }
    paths
}

/// What became of an attempt to post a message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Posted {
    Ok,
    /// The encoded message is larger than the wire cap.
    TooLarge,
    /// Encoding worked, but the notification centre itself was unavailable.
    Unavailable,
}

fn post(bundle_id: &str, message: &ExtToApp) -> Posted {
    let Some(json) = encode(message) else {
        return Posted::TooLarge;
    };
    post_json(bundle_id, &json)
}

fn post_json(bundle_id: &str, json: &str) -> Posted {
    unsafe {
        let center: *mut AnyObject =
            msg_send![class!(NSDistributedNotificationCenter), defaultCenter];
        if center.is_null() {
            return Posted::Unavailable;
        }
        let name = nsstring(&format!("{bundle_id}.finder.ext2app"));
        let payload = nsstring(json);
        let _: () = msg_send![
            center,
            postNotificationName: name,
            object: payload,
            userInfo: std::ptr::null::<AnyObject>(),
            deliverImmediately: true
        ];
    }
    Posted::Ok
}

unsafe fn register_observer(bundle_id: &str) {
    let class = observer_class();
    let observer: *mut AnyObject = msg_send![class, new];
    if observer.is_null() {
        return;
    }
    OBSERVER.store(observer as usize, Ordering::SeqCst);
    let center: *mut AnyObject = msg_send![class!(NSDistributedNotificationCenter), defaultCenter];
    let name = nsstring(&format!("{bundle_id}.finder.app2ext"));
    let _: () = msg_send![
        center,
        addObserver: observer,
        selector: sel!(handleAppMessage:),
        name: name,
        object: std::ptr::null::<AnyObject>()
    ];
}

fn observer_class() -> *mut AnyObject {
    use objc2::runtime::ClassBuilder;
    /// The process-lifetime class pointer. Registration happens once; the raw pointer is handed to
    /// the runtime, which owns the class for the life of the process.
    struct ClassPtr(*mut AnyObject);
    unsafe impl Send for ClassPtr {}
    unsafe impl Sync for ClassPtr {}
    static CLASS: OnceLock<ClassPtr> = OnceLock::new();
    CLASS
        .get_or_init(|| unsafe {
            let mut builder =
                ClassBuilder::new(c"OhMyTabFinderExtObserver", class!(NSObject)).expect("observer");
            builder.add_method::<AnyObject, _>(
                sel!(handleAppMessage:),
                handle_app_message as unsafe extern "C" fn(*mut AnyObject, Sel, *mut AnyObject),
            );
            builder.add_method::<AnyObject, _>(
                sel!(rootsRevertOnMain:),
                roots_revert_on_main as unsafe extern "C" fn(*mut AnyObject, Sel, *mut AnyObject),
            );
            ClassPtr(builder.register() as *const _ as *mut AnyObject)
        })
        .0
}

unsafe extern "C" fn handle_app_message(
    _this: *mut AnyObject,
    _cmd: Sel,
    notification: *mut AnyObject,
) {
    crate::guard::void("handleAppMessage", || unsafe {
        if notification.is_null() {
            return;
        }
        let payload: *mut AnyObject = msg_send![notification, object];
        if payload.is_null() {
            return;
        }
        handle_message(&nsstring_to_rust(payload));
    });
}

/// Main-thread half of the orphaned-host fallback: give the volumes their Finder icons back.
unsafe extern "C" fn roots_revert_on_main(
    _this: *mut AnyObject,
    _cmd: Sel,
    _argument: *mut AnyObject,
) {
    crate::guard::void("rootsRevertOnMain", || {
        if host_is_orphaned() && crate::roots::applied_covers_volumes() {
            crate::roots::revert();
        }
    });
}

fn handle_message(json: &str) {
    let Some(shared) = shared() else {
        return;
    };
    let Some(message): Option<AppToExt> = decode(json) else {
        log(&format!(
            "dropped a malformed app message ({} bytes)",
            json.len()
        ));
        return;
    };
    match message {
        AppToExt::State {
            protocol_version,
            host_bundle_id,
            host_instance,
            model,
            roots,
        } => {
            if protocol_version != PROTOCOL_VERSION || host_bundle_id != shared.host_bundle_id {
                return;
            }
            // A launch whose successor is already talking is gone; a message it posted before it
            // died must not revive its set (or its menu) after the successor replaced them.
            let current = shared
                .host_instance
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            let verified = crate::roots::host_pid_verified(&host_instance, &shared.host_bundle_id);
            // The app answers every heartbeat, so a pid silent for several beats is gone: that is
            // the one case where a reused pid may legitimately appear with a new stamp.
            let silent = shared
                .last_state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .elapsed()
                > SYNC_INTERVAL * 3;
            if !crate::roots::admit(&current, &host_instance, verified, silent) {
                return;
            }
            // Before the model bookkeeping, and with no lock held: the roots path may install a
            // set through Finder's controller. The set's owner travels with the message, so a
            // restarted app's counter is never compared with the previous instance's.
            crate::roots::on_state(&host_instance, roots);
            let update = cache_update(
                &shared
                    .host_instance
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone(),
                &host_instance,
                model.as_ref().map(|model| model.model_version),
                shared.model_version.load(Ordering::SeqCst),
            );
            *shared
                .host_instance
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = host_instance;
            if update.invalidate || update.adopt_version.is_some() {
                let mut cached = shared
                    .model
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if update.invalidate {
                    *cached = None;
                }
                if let Some(incoming) = model.as_ref() {
                    if update.adopt_version.is_some() {
                        *cached = Some(incoming.clone());
                    }
                }
            }
            if let Some(version) = update.adopt_version {
                shared.model_version.store(version, Ordering::SeqCst);
            }
            *shared
                .last_state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Instant::now();
        }
        AppToExt::Ack { .. } => {
            *shared
                .last_state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Instant::now();
        }
        AppToExt::Quit { host_instance } => {
            // A quit that names the launch it belongs to is obeyed only by that launch's
            // extension state; one left over from a previous process must not clear the model (or
            // the volume coverage) the current one just published. A v3 bare quit names nothing
            // and is still obeyed.
            if let Some(instance) = host_instance {
                if crate::roots::is_retired(&instance) {
                    return;
                }
                let current = shared
                    .host_instance
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone();
                if current != instance {
                    return;
                }
                // Deliberately not retired: any local process can post a quit on this channel, and
                // a forged one must not keep the running app out. The app's next message takes the
                // extension back within one heartbeat; a real quit is followed by silence, and
                // silence is what expires the menus.
            }
            *shared
                .model
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
            // The app decides whether to resend a model by comparing versions, so a cleared model
            // has to look older than anything the app has: otherwise the next heartbeat reports the
            // old version, the app omits the model, and the menu stays empty until some config
            // change.
            shared.model_version.store(0, Ordering::SeqCst);
            *shared
                .last_state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Instant::now() - MODEL_TTL;
            // The app is going away: its menus are gone, so stop covering volumes and give their
            // Finder icons back.
            crate::roots::revert();
        }
    }
}
/// Whether the cached model has outlived the app's last message. Pure, so the rule can be asserted
/// without waiting: a model older than the TTL means the app is gone and no items are offered.
fn model_is_stale(elapsed: std::time::Duration, ttl: std::time::Duration) -> bool {
    elapsed > ttl
}

#[cfg(test)]
mod tests {
    use super::model_is_stale;
    use std::time::Duration;

    #[test]
    fn a_model_older_than_the_ttl_is_stale() {
        assert!(model_is_stale(
            Duration::from_secs(46),
            Duration::from_secs(45)
        ));
    }

    #[test]
    fn a_freshly_synced_model_is_not_stale() {
        assert!(!model_is_stale(
            Duration::from_secs(5),
            Duration::from_secs(45)
        ));
        assert!(!model_is_stale(
            Duration::from_secs(45),
            Duration::from_secs(45)
        ));
    }
}
/// What a received `State` means for the extension's cache.
#[derive(Debug, PartialEq, Eq)]
struct CacheUpdate {
    /// The cached model belongs to another app process and must be dropped.
    invalidate: bool,
    /// The received model is authoritative; adopt it and this version.
    adopt_version: Option<u64>,
}

/// Decide what to do with a State message.
///
/// Pure, because the failure mode is a state transition, not a rendering one: an app restart
/// resets its model versions, so an instance change always invalidates what the cache holds. When
/// the message carries no model (the app had nothing newer to send), the old model must NOT be
/// re-labelled as belonging to the new instance -- that would leave a stale menu looking current and
/// suppress every later resend.
fn cache_update(
    cached_instance: &str,
    incoming_instance: &str,
    incoming_version: Option<u64>,
    cached_version: u64,
) -> CacheUpdate {
    let instance_changed = cached_instance != incoming_instance;
    match (instance_changed, incoming_version) {
        (true, None) => CacheUpdate {
            invalidate: true,
            adopt_version: Some(0),
        },
        (true, Some(version)) => CacheUpdate {
            invalidate: false,
            adopt_version: Some(version),
        },
        (false, Some(version)) if version >= cached_version => CacheUpdate {
            invalidate: false,
            adopt_version: Some(version),
        },
        _ => CacheUpdate {
            invalidate: false,
            adopt_version: None,
        },
    }
}

#[cfg(test)]
mod cache_tests {
    use super::cache_update;

    /// The sequence from the review: extension A misses the new instance's first broadcast, then
    /// receives a model-less State from a sibling's sync. The old model must be dropped and the
    /// version reset, so A's next sync asks for a full model again.
    #[test]
    fn a_model_less_state_from_a_new_instance_invalidates_the_cache() {
        let update = cache_update("old", "new", None, 7);
        assert!(update.invalidate);
        assert_eq!(update.adopt_version, Some(0));
    }

    #[test]
    fn a_new_instance_with_a_model_is_adopted_even_if_its_version_is_lower() {
        let update = cache_update("old", "new", Some(2), 7);
        assert!(!update.invalidate);
        assert_eq!(update.adopt_version, Some(2));
    }

    #[test]
    fn the_same_instance_keeps_a_newer_cached_model() {
        let update = cache_update("same", "same", Some(1), 3);
        assert!(!update.invalidate);
        assert_eq!(update.adopt_version, None);
    }

    #[test]
    fn the_same_instance_adopts_an_equal_or_newer_version() {
        assert_eq!(
            cache_update("same", "same", Some(3), 3).adopt_version,
            Some(3)
        );
        assert_eq!(
            cache_update("same", "same", Some(4), 3).adopt_version,
            Some(4)
        );
    }
}
