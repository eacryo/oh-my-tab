//! Clipboard subsystem · barcode: local QR recognition and payload classification.
//!
//! Recognition uses the system Vision framework only. Payloads are clipboard content: they are
//! never logged, and the only copy handed to another application is the one the user explicitly
//! asks for from the detail panel.

use super::*;

#[link(name = "Vision", kind = "framework")]
extern "C" {
    static VNBarcodeSymbologyQR: *mut AnyObject;
}

/// Scan image bytes for QR payloads with Vision. `None` means the scan itself could not run or
/// the image could not be decoded; `Some(vec![])` is a completed scan with no QR code in it.
///
/// Runs synchronously on the caller's thread. Vision is used through Objective-C objects whose
/// signatures objc2 verifies in debug builds; no payload or image byte is logged.
pub(super) unsafe fn scan_qr_payloads(bytes: &[u8]) -> Option<Vec<String>> {
    if bytes.is_empty() {
        return None;
    }
    let pool: *mut AnyObject = msg_send![class!(NSAutoreleasePool), new];
    let result = scan_qr_payloads_inner(bytes);
    let _: () = msg_send![pool, drain];
    result
}

unsafe fn scan_qr_payloads_inner(bytes: &[u8]) -> Option<Vec<String>> {
    let data: *mut AnyObject = msg_send![
        class!(NSData),
        dataWithBytes: bytes.as_ptr() as *const c_void,
        length: bytes.len()
    ];
    if data.is_null() {
        return None;
    }

    let request_cls = class!(VNDetectBarcodesRequest);
    let request: *mut AnyObject = msg_send![request_cls, alloc];
    let request: *mut AnyObject = msg_send![request, init];
    if request.is_null() {
        return None;
    }
    let handler_cls = class!(VNSequenceRequestHandler);
    let handler: *mut AnyObject = msg_send![handler_cls, alloc];
    let handler: *mut AnyObject = msg_send![handler, init];
    if handler.is_null() {
        release_obj(request);
        return None;
    }

    let symbology = VNBarcodeSymbologyQR;
    let sym_values = [symbology];
    let symbologies: *mut AnyObject = msg_send![class!(NSArray), alloc];
    let symbologies: *mut AnyObject = msg_send![
        symbologies,
        initWithObjects: sym_values.as_ptr(),
        count: sym_values.len()
    ];
    if symbologies.is_null() {
        release_obj(handler);
        release_obj(request);
        return None;
    }
    let _: () = msg_send![request, setSymbologies: symbologies];

    let request_values = [request];
    let requests: *mut AnyObject = msg_send![class!(NSArray), alloc];
    let requests: *mut AnyObject = msg_send![
        requests,
        initWithObjects: request_values.as_ptr(),
        count: request_values.len()
    ];
    if requests.is_null() {
        release_obj(symbologies);
        release_obj(handler);
        release_obj(request);
        return None;
    }

    let mut error: *mut AnyObject = std::ptr::null_mut();
    let ok: bool = msg_send![
        handler,
        performRequests: requests,
        onImageData: data,
        error: &mut error
    ];
    let mut payloads = Vec::new();
    if ok {
        let results: *mut AnyObject = msg_send![request, results];
        if !results.is_null() {
            let count: usize = msg_send![results, count];
            for index in 0..count {
                let observation: *mut AnyObject = msg_send![results, objectAtIndex: index];
                let payload: *mut AnyObject = msg_send![observation, payloadStringValue];
                if payload.is_null() {
                    continue;
                }
                let payload = nsstring_to_rust(payload);
                if !payloads.iter().any(|seen| seen == &payload) {
                    payloads.push(payload);
                }
            }
        }
    }

    release_obj(requests);
    release_obj(symbologies);
    release_obj(handler);
    release_obj(request);
    ok.then_some(payloads)
}

/// One bounded background scan request. Captured bytes are carried transiently by Arc; file copies
/// still keep no persistent shadow copy, but moving or deleting the source after capture cannot
/// erase a recognition result that was already derivable at the capture boundary.
pub(super) struct BarcodeScanJob {
    hash: u64,
    data: Option<Arc<Vec<u8>>>,
    generation: u64,
    epoch: u64,
    recognition_generation: u64,
    accounted_bytes: u64,
}

/// Finished scans waiting for the main thread. Bounded by the bounded scan queue plus the one job
/// currently running; results carry no image bytes.
type PendingBarcodeScan = (u64, u64, u64, u64, Vec<String>);
static BARCODE_SCAN_RESULTS: LazyLock<Mutex<Vec<PendingBarcodeScan>>> =
    LazyLock::new(|| Mutex::new(Vec::new()));
type BarcodeScanInflightKey = (u64, u64, u64, u64);
static BARCODE_SCAN_INFLIGHT: LazyLock<Mutex<HashSet<BarcodeScanInflightKey>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));
static BARCODE_SCAN_SENDER: OnceLock<Option<std::sync::mpsc::SyncSender<BarcodeScanJob>>> =
    OnceLock::new();
static BARCODE_RECOGNITION_GENERATION: AtomicU64 = AtomicU64::new(0);
static BARCODE_SCAN_PENDING_BYTES: AtomicU64 = AtomicU64::new(0);
const BARCODE_SCAN_PENDING_BYTES_BUDGET: u64 = 64 * 1024 * 1024;

fn barcode_scan_sender() -> Option<&'static std::sync::mpsc::SyncSender<BarcodeScanJob>> {
    BARCODE_SCAN_SENDER
        .get_or_init(|| {
            let (sender, receiver) = std::sync::mpsc::sync_channel::<BarcodeScanJob>(16);
            std::thread::Builder::new()
                .name("clip-barcode-scan".into())
                .spawn(move || {
                    while let Ok(job) = receiver.recv() {
                        unsafe { run_barcode_scan_job(&job) };
                    }
                })
                .ok()
                .map(|_| sender)
        })
        .as_ref()
}

/// Invalidate work queued while recognition was enabled. Called for every transition to disabled,
/// so turning the switch back on cannot resurrect a pre-disable scan.
pub(crate) fn note_barcode_recognition_disabled() {
    BARCODE_RECOGNITION_GENERATION.fetch_add(1, Ordering::SeqCst);
}

fn barcode_recognition_generation() -> u64 {
    BARCODE_RECOGNITION_GENERATION.load(Ordering::SeqCst)
}

/// Pure admission rule for the scan queue's original-byte budget.
pub(super) fn barcode_scan_byte_budget_admits(pending: u64, additional: u64) -> bool {
    pending.saturating_add(additional) <= BARCODE_SCAN_PENDING_BYTES_BUDGET
}

fn reserve_barcode_scan_bytes(bytes: u64) -> bool {
    loop {
        let pending = BARCODE_SCAN_PENDING_BYTES.load(Ordering::SeqCst);
        if !barcode_scan_byte_budget_admits(pending, bytes) {
            return false;
        }
        if BARCODE_SCAN_PENDING_BYTES
            .compare_exchange(pending, pending + bytes, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            return true;
        }
    }
}

fn barcode_scan_already_completed(hash: u64) -> bool {
    CLIP_HISTORY.lock().unwrap().iter().any(|entry| {
        entry
            .image
            .as_ref()
            .is_some_and(|image| image.hash == hash && image.barcode_payloads.is_some())
    })
}

/// The recognized payloads the feature switch currently allows the UI to use. Stored scans stay
/// in the entry, but a disabled feature neither derives new affordances nor exposes their text.
pub(super) fn enabled_barcode_payloads(image: &ImageEntry, enabled: bool) -> Option<&[String]> {
    if !enabled {
        return None;
    }
    image
        .barcode_payloads
        .as_deref()
        .filter(|payloads| !payloads.is_empty())
}

pub(super) fn visible_barcode_payloads(image: &ImageEntry) -> Option<&[String]> {
    enabled_barcode_payloads(image, recognize_qr_codes())
}

/// Join payloads for the row's single-line text column. Payloads themselves may be multi-line
/// (vCard, Wi-Fi, calendar), and a line break inside one must not become a second row paragraph.
fn barcode_row_text_for_payloads(payloads: &[String]) -> String {
    payloads
        .iter()
        .map(|payload| {
            payload
                .chars()
                .map(|ch| if ch == '\r' || ch == '\n' { ' ' } else { ch })
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join(" · ")
}

/// The single-line form of the recognized payloads shown beside an image row's thumbnail.
pub(super) fn barcode_row_text(entry: &ClipEntry) -> Option<String> {
    let payloads = entry.image.as_ref().and_then(visible_barcode_payloads)?;
    Some(barcode_row_text_for_payloads(payloads))
}

/// The row badge's compact count label.
pub(super) fn barcode_count_title(count: usize) -> String {
    if count == 1 {
        "QR".to_string()
    } else {
        format!("QR×{count}")
    }
}

fn barcode_scan_inflight_key(
    hash: u64,
    generation: u64,
    epoch: u64,
    recognition_generation: u64,
) -> BarcodeScanInflightKey {
    (hash, generation, epoch, recognition_generation)
}

/// Queue local QR recognition for a capture that has already passed its pasteboard boundary.
/// Scanning never falls back to the main thread: if the bounded worker is unavailable or full,
/// this copy simply remains unscanned rather than blocking typing, input monitoring or the UI.
pub(super) fn schedule_barcode_scan(hash: u64, data: Option<Arc<Vec<u8>>>) {
    let accounted_bytes = data.as_ref().map_or(0, |bytes| bytes.len() as u64);
    if hash == 0 || !recognize_qr_codes() || barcode_scan_already_completed(hash) {
        return;
    }
    let generation = cache_generation();
    let epoch = hash_epoch_for_new_job(hash);
    let recognition_generation = barcode_recognition_generation();
    let key = barcode_scan_inflight_key(hash, generation, epoch, recognition_generation);
    if !reserve_barcode_scan_bytes(accounted_bytes) {
        return;
    }
    {
        let mut inflight = BARCODE_SCAN_INFLIGHT.lock().unwrap();
        if !inflight.insert(key) {
            BARCODE_SCAN_PENDING_BYTES.fetch_sub(accounted_bytes, Ordering::SeqCst);
            return;
        }
    }
    let job = BarcodeScanJob {
        hash,
        data,
        generation,
        epoch,
        recognition_generation,
        accounted_bytes,
    };
    let queued = barcode_scan_sender().is_some_and(|sender| sender.try_send(job).is_ok());
    if !queued {
        BARCODE_SCAN_INFLIGHT.lock().unwrap().remove(&key);
        BARCODE_SCAN_PENDING_BYTES.fetch_sub(accounted_bytes, Ordering::SeqCst);
    }
}

/// Whether a scan queued in one cache generation/hash epoch may still be used. This is the pure
/// lifecycle predicate shared by the worker and the main-thread apply callback: deletion advances
/// the hash epoch, clearing advances the generation, and turning recognition off withdraws consent
/// even for work already queued.
pub(super) fn barcode_scan_result_applicable(
    job_generation: u64,
    current_generation: u64,
    job_epoch: u64,
    current_epoch: u64,
    job_recognition_generation: u64,
    current_recognition_generation: u64,
    recognition_enabled: bool,
) -> bool {
    job_generation == current_generation
        && job_epoch == current_epoch
        && job_recognition_generation == current_recognition_generation
        && recognition_enabled
}

/// The scan itself. It consumes the bytes captured at the pasteboard boundary, so a moved,
/// missing or modified file cannot change what the historical copy scans as.
unsafe fn run_barcode_scan_job(job: &BarcodeScanJob) {
    let key = barcode_scan_inflight_key(
        job.hash,
        job.generation,
        job.epoch,
        job.recognition_generation,
    );
    let finish_unpublished = |inflight: &Mutex<HashSet<BarcodeScanInflightKey>>| {
        inflight.lock().unwrap().remove(&key);
    };
    if !barcode_scan_result_applicable(
        job.generation,
        cache_generation(),
        job.epoch,
        current_hash_epoch(job.hash),
        job.recognition_generation,
        barcode_recognition_generation(),
        recognize_qr_codes(),
    ) {
        BARCODE_SCAN_PENDING_BYTES.fetch_sub(job.accounted_bytes, Ordering::SeqCst);
        finish_unpublished(&BARCODE_SCAN_INFLIGHT);
        return;
    }
    let scanned = job.data.as_ref().and_then(|bytes| scan_qr_payloads(bytes));
    let mut published = false;
    if let Some(payloads) = scanned {
        // The main thread re-validates before applying; this worker-side check only avoids a
        // needless hop in the common deletion case.
        if barcode_scan_result_applicable(
            job.generation,
            cache_generation(),
            job.epoch,
            current_hash_epoch(job.hash),
            job.recognition_generation,
            barcode_recognition_generation(),
            recognize_qr_codes(),
        ) {
            BARCODE_SCAN_RESULTS.lock().unwrap().push((
                job.hash,
                job.generation,
                job.epoch,
                job.recognition_generation,
                payloads,
            ));
            published = true;
            let target = observer();
            let _: () = msg_send![
                target,
                performSelectorOnMainThread: sel!(barcodeScanReady:),
                withObject: std::ptr::null_mut::<AnyObject>(),
                waitUntilDone: false
            ];
        }
    }
    BARCODE_SCAN_PENDING_BYTES.fetch_sub(job.accounted_bytes, Ordering::SeqCst);
    if !published {
        finish_unpublished(&BARCODE_SCAN_INFLIGHT);
    }
}

/// Apply one content-derived scan result to every still-present entry with the same image bytes.
/// Existing results win: a disabled/failed later scan must not erase a payload the user can act on.
/// Pure with respect to the supplied history, which keeps the merge rule unit-testable.
pub(super) fn apply_barcode_payloads_to_history(
    history: &mut [ClipEntry],
    hash: u64,
    payloads: &[String],
) -> bool {
    let mut changed = false;
    for entry in history.iter_mut() {
        let Some(image) = entry.image.as_mut() else {
            continue;
        };
        if image.hash == hash && image.barcode_payloads.is_none() {
            image.barcode_payloads = Some(payloads.to_vec());
            changed = true;
        }
    }
    changed
}

/// The live entry a completion may repaint. The returned entry is found by the identity of the
/// detail actually on screen, never by the list's current numeric selection: copying another item
/// may reorder the rows while detail A is open, and repainting by position would silently turn it
/// into detail B.
pub(super) fn barcode_scan_detail_entry_to_refresh<'a>(
    history: &'a [ClipEntry],
    detail_visible: bool,
    rendered_entry: Option<&ClipEntry>,
    visually_changed_hashes: &HashSet<u64>,
) -> Option<&'a ClipEntry> {
    if !detail_visible {
        return None;
    }
    let rendered = rendered_entry?;
    let rendered_hash = rendered.image.as_ref()?.hash;
    if !visually_changed_hashes.contains(&rendered_hash) {
        return None;
    }
    history
        .iter()
        .find(|entry| same_clip_entry_identity(entry, rendered))
}

/// Main-thread completion callback. Validation happens again here because deletion, clearing or a
/// settings change can land between the worker's check and this runloop turn.
pub(super) extern "C" fn barcode_scan_ready(
    _self: *mut c_void,
    _cmd: Sel,
    _sender: *mut AnyObject,
) {
    callback_guard::void("barcode_scan_ready", || {
        let results = {
            let mut pending = BARCODE_SCAN_RESULTS.lock().unwrap();
            std::mem::take(&mut *pending)
        };
        let mut changed = false;
        let mut visually_changed_hashes = HashSet::new();
        for (hash, generation, epoch, recognition_generation, payloads) in results {
            BARCODE_SCAN_INFLIGHT.lock().unwrap().remove(&(
                hash,
                generation,
                epoch,
                recognition_generation,
            ));
            if !barcode_scan_result_applicable(
                generation,
                cache_generation(),
                epoch,
                current_hash_epoch(hash),
                recognition_generation,
                barcode_recognition_generation(),
                recognize_qr_codes(),
            ) {
                continue;
            }
            let mut history = CLIP_HISTORY.lock().unwrap();
            if apply_barcode_payloads_to_history(&mut history, hash, &payloads) {
                changed = true;
                if !payloads.is_empty() {
                    visually_changed_hashes.insert(hash);
                }
            }
        }
        if changed {
            bump_history_revision();
            save_history();
            // A payload can make the row newly match the active search and insert it above the
            // selection. Rebuild by entry identity here; a numeric clamp would make Enter or
            // Backspace address the inserted row while detail still shows the old one.
            if PICKER_VISIBLE.load(Ordering::SeqCst) && PICKER_WINDOW.lock().unwrap().is_some() {
                unsafe { detail::rebuild_rows_preserving_selection() };
            }
            let rendered_entry = super::picker::detail_rendered_entry();
            let entry_to_refresh = {
                let history = CLIP_HISTORY.lock().unwrap();
                barcode_scan_detail_entry_to_refresh(
                    &history,
                    detail_visible(),
                    rendered_entry.as_ref(),
                    &visually_changed_hashes,
                )
                .cloned()
            };
            if let Some(entry) = entry_to_refresh {
                unsafe { super::picker::show_detail_for_entry(entry) };
            }
        }
    });
}

/// What the payload semantically is. Recognition never executes anything; this classification
/// only decides which explicit actions the detail panel may offer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BarcodeKind {
    Link,
    Email,
    Phone,
    Wifi,
    Contact,
    Text,
}

/// The parsed Wi-Fi fields. `password` stays optional because a missing `P:` field is not the
/// same as an empty one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct WifiNetwork {
    pub(super) ssid: String,
    pub(super) security: String,
    pub(super) password: Option<String>,
}

/// A payload plus the derived action data. `payload` remains verbatim; `open_target` is the only
/// value that may be handed to NSWorkspace, and it exists only for a recognized safe scheme.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ClassifiedBarcode {
    pub(super) payload: String,
    pub(super) kind: BarcodeKind,
    pub(super) open_target: Option<String>,
    pub(super) wifi: Option<WifiNetwork>,
}

/// Classify one payload with the same payload/action separation as PeachPic: only valid
/// http/https, mailto and tel payloads become openable; everything else is copy-only.
pub(super) fn classify_barcode_payload(payload: &str) -> ClassifiedBarcode {
    let trimmed = payload.trim();
    let lowered = trimmed.to_ascii_lowercase();
    let mut result = ClassifiedBarcode {
        payload: payload.to_string(),
        kind: BarcodeKind::Text,
        open_target: None,
        wifi: None,
    };

    if lowered.starts_with("http://") || lowered.starts_with("https://") {
        if let Some(target) = valid_http_target(trimmed) {
            result.kind = BarcodeKind::Link;
            result.open_target = Some(target);
        }
        return result;
    }
    if lowered.starts_with("mailto:") {
        let rest = &trimmed["mailto:".len()..];
        let address = rest.split('?').next().unwrap_or("");
        if valid_mail_address(address) {
            result.kind = BarcodeKind::Email;
            result.open_target = Some(format!("mailto:{address}"));
        }
        return result;
    }
    if lowered.starts_with("tel:") {
        let number = &trimmed["tel:".len()..];
        if valid_telephone_number(number) {
            let dialable: String = number
                .chars()
                .filter(|ch| ch.is_ascii_digit() || *ch == '+')
                .collect();
            result.kind = BarcodeKind::Phone;
            result.open_target = Some(format!("tel:{dialable}"));
        }
        return result;
    }
    if lowered.starts_with("wifi:") {
        result.kind = BarcodeKind::Wifi;
        result.wifi = wifi_network_from(&trimmed["wifi:".len()..]);
        return result;
    }
    if lowered.starts_with("begin:vcard") {
        result.kind = BarcodeKind::Contact;
    }
    result
}

/// Parse the authority of an HTTP(S) URL just far enough to decide whether opening it is safe and
/// which host may be shown. This is deliberately conservative because the app does not carry a URL
/// parser dependency: whitespace/control characters, backslashes, empty hosts, unbracketed IPv6,
/// empty or non-numeric ports and out-of-range ports all keep the payload copy-only.
fn valid_http_host(trimmed: &str) -> Option<&str> {
    if trimmed
        .chars()
        .any(|ch| ch.is_whitespace() || ch.is_control() || ch == '\\')
    {
        return None;
    }
    let scheme_end = trimmed.find("://")?;
    let scheme = &trimmed[..scheme_end];
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let rest = &trimmed[scheme_end + 3..];
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() {
        return None;
    }
    let hostport = authority.rsplit('@').next().unwrap_or(authority);
    if hostport.is_empty() {
        return None;
    }

    if let Some(after_open) = hostport.strip_prefix('[') {
        let close = after_open.find(']')?;
        let literal = &after_open[..close];
        if literal.parse::<std::net::Ipv6Addr>().is_err() {
            return None;
        }
        let host = &hostport[..close + 2];
        let suffix = &after_open[close + 1..];
        if !suffix.is_empty() {
            let port = suffix.strip_prefix(':')?;
            if port.is_empty()
                || !port.chars().all(|ch| ch.is_ascii_digit())
                || port.parse::<u32>().ok()? > 65535
            {
                return None;
            }
        }
        return (!host.is_empty()).then_some(host);
    }

    if hostport.matches(':').count() > 1 {
        return None;
    }
    let (host, port) = match hostport.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (hostport, None),
    };
    if host.is_empty()
        || host.chars().any(|ch| {
            ch.is_whitespace() || ch.is_control() || matches!(ch, '/' | '?' | '#' | '@' | '[' | ']')
        })
    {
        return None;
    }
    if let Some(port) = port {
        if port.is_empty()
            || !port.chars().all(|ch| ch.is_ascii_digit())
            || port.parse::<u32>().ok()? > 65535
        {
            return None;
        }
    }
    Some(host)
}

/// Whether Foundation can construct the exact URL object that the Open action will later hand to
/// NSWorkspace. The manual authority check above decides the displayed host; this runtime parse is
/// the final validity gate for percent escapes and other URL grammar the authority check does not
/// try to reimplement.
fn nsurl_accepts_exact_target(trimmed: &str) -> bool {
    unsafe {
        let pool: *mut AnyObject = msg_send![class!(NSAutoreleasePool), new];
        let text = make_nsstring(trimmed);
        let accepted = if text.is_null() {
            false
        } else {
            let url: *mut AnyObject = msg_send![class!(NSURL), URLWithString: text];
            release_obj(text);
            !url.is_null()
        };
        let _: () = msg_send![pool, drain];
        accepted
    }
}

/// A deliberately conservative HTTP(S) check. The same validated target decides both whether the
/// action exists and which host the card displays, so a malformed authority cannot gain an Open
/// button that is guaranteed to fail when clicked.
fn valid_http_target(trimmed: &str) -> Option<String> {
    valid_http_host(trimmed)?;
    if !nsurl_accepts_exact_target(trimmed) {
        return None;
    }
    Some(trimmed.to_string())
}

fn valid_mail_address(address: &str) -> bool {
    if !address.contains('@')
        || address
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return false;
    }
    let mut parts = address.split('@');
    let (Some(local), Some(domain), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    !local.is_empty() && domain.contains('.') && !domain.starts_with('.') && !domain.ends_with('.')
}

fn valid_telephone_number(number: &str) -> bool {
    if number.is_empty() || !number.chars().any(|ch| ch.is_ascii_digit()) {
        return false;
    }
    if !number
        .chars()
        .all(|ch| ch.is_ascii_digit() || matches!(ch, '+' | '-' | ' ' | '(' | ')'))
    {
        return false;
    }
    let pluses = number.chars().filter(|ch| *ch == '+').count();
    if pluses > 0 {
        return pluses == 1 && number.trim_start().starts_with('+');
    }
    number
        .chars()
        .next()
        .is_some_and(|ch| ch.is_ascii_digit() || ch == '(' || ch == ' ')
}

fn wifi_network_from(body: &str) -> Option<WifiNetwork> {
    let mut ssid = None;
    let mut security = String::new();
    let mut password = None;
    for field in escaped_fields(body) {
        let mut chars = field.chars();
        let Some(key) = chars.next() else { continue };
        if chars.next() != Some(':') {
            continue;
        }
        let value: String = chars.collect();
        match key.to_ascii_uppercase() {
            'S' => ssid = Some(value),
            'T' => security = value,
            'P' => password = Some(value),
            _ => {}
        }
    }
    let ssid = ssid.filter(|value| !value.is_empty())?;
    Some(WifiNetwork {
        ssid,
        security,
        password,
    })
}

/// Split a WIFI body on unescaped semicolons and unescape every field. A trailing backslash is
/// literal, matching the payload format rather than silently dropping it.
fn escaped_fields(body: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut current = String::new();
    let mut escaping = false;
    for ch in body.chars() {
        if escaping {
            current.push(ch);
            escaping = false;
        } else if ch == '\\' {
            escaping = true;
        } else if ch == ';' {
            fields.push(std::mem::take(&mut current));
        } else {
            current.push(ch);
        }
    }
    if escaping {
        current.push('\\');
    }
    if !current.is_empty() {
        fields.push(current);
    }
    fields
}

/// A short display title for one classified payload: host for links, SSID for Wi-Fi, the payload
/// itself otherwise.
pub(super) fn barcode_title(classified: &ClassifiedBarcode) -> String {
    match classified.kind {
        BarcodeKind::Link => classified
            .open_target
            .as_deref()
            .and_then(|target| valid_http_host(target).map(str::to_string))
            .filter(|host| !host.is_empty())
            .unwrap_or_else(|| classified.payload.clone()),
        BarcodeKind::Wifi => classified
            .wifi
            .as_ref()
            .map(|wifi| wifi.ssid.clone())
            .filter(|ssid| !ssid.is_empty())
            .unwrap_or_else(|| classified.payload.clone()),
        _ => classified.payload.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_classification_keeps_only_valid_http_targets_openable() {
        let _session = crate::clipboard::shared_storage_session();
        let valid = classify_barcode_payload("https://example.com/a?x=1");
        assert_eq!(valid.kind, BarcodeKind::Link);
        assert_eq!(
            valid.open_target.as_deref(),
            Some("https://example.com/a?x=1")
        );
        assert_eq!(barcode_title(&valid), "example.com");

        let invalid = classify_barcode_payload("https://");
        assert_eq!(invalid.kind, BarcodeKind::Text);
        assert_eq!(invalid.open_target, None);

        for malformed in [
            "https://example.com:abc/path",
            "https://example.com:/path",
            "https://:443/path",
            "https://example.com:65536/",
            "https://exa mple.com/",
            "https://example.com\\@evil.test/",
            "https://[]/",
            "https://[example.com]/",
            "https://[::g]/",
            "https://[1:2]/",
            "https://%ZZ/",
        ] {
            let classified = classify_barcode_payload(malformed);
            assert_eq!(classified.kind, BarcodeKind::Text, "{malformed}");
            assert_eq!(classified.open_target, None, "{malformed}");
        }

        let ported = classify_barcode_payload("https://user@example.com:443/a");
        assert_eq!(ported.kind, BarcodeKind::Link);
        assert_eq!(barcode_title(&ported), "example.com");

        let ipv6 = classify_barcode_payload("https://[2001:db8::1]:443/a");
        assert_eq!(ipv6.kind, BarcodeKind::Link);
        assert_eq!(barcode_title(&ipv6), "[2001:db8::1]");
        assert_eq!(
            classify_barcode_payload("https://2001:db8::1/a").kind,
            BarcodeKind::Text,
            "unbracketed IPv6 remains copy-only"
        );
    }

    #[test]
    fn mail_and_phone_classification_follow_the_writable_forms() {
        let _session = crate::clipboard::shared_storage_session();
        let mail = classify_barcode_payload("mailto:person@example.com?subject=x");
        assert_eq!(mail.kind, BarcodeKind::Email);
        assert_eq!(
            mail.open_target.as_deref(),
            Some("mailto:person@example.com")
        );

        for malformed in ["mailto:not-an-address", "mailto:bad\tlocal@example.com"] {
            let bad_mail = classify_barcode_payload(malformed);
            assert_eq!(bad_mail.kind, BarcodeKind::Text, "{malformed}");
            assert_eq!(bad_mail.open_target, None, "{malformed}");
        }

        let phone = classify_barcode_payload("tel:+1 (555) 123-4567");
        assert_eq!(phone.kind, BarcodeKind::Phone);
        assert_eq!(phone.open_target.as_deref(), Some("tel:+15551234567"));

        let bad_phone = classify_barcode_payload("tel:12+34");
        assert_eq!(bad_phone.kind, BarcodeKind::Text);
    }

    #[test]
    fn wifi_fields_honor_escapes_and_never_turn_the_password_into_payload_loss() {
        let _session = crate::clipboard::shared_storage_session();
        let wifi = classify_barcode_payload("WIFI:S:Home\\;Net;T:WPA;P:pa\\:ss\\;word;;");
        assert_eq!(wifi.kind, BarcodeKind::Wifi);
        let network = wifi.wifi.expect("a SSID makes a Wi-Fi network");
        assert_eq!(network.ssid, "Home;Net");
        assert_eq!(network.security, "WPA");
        assert_eq!(network.password.as_deref(), Some("pa:ss;word"));
        assert_eq!(wifi.payload, "WIFI:S:Home\\;Net;T:WPA;P:pa\\:ss\\;word;;");
    }

    #[test]
    fn enabled_barcode_payloads_follow_the_switch_and_ignore_empty_scans() {
        let _session = crate::clipboard::shared_storage_session();
        let image = |payloads: Option<Vec<String>>| ImageEntry {
            uti: "public.png".to_string(),
            hash: 7,
            data_path: std::path::PathBuf::new(),
            preview_png: Arc::new(vec![1]),
            source_path: None,
            barcode_payloads: payloads,
        };
        let scanned = image(Some(vec!["https://example.com".to_string()]));
        assert_eq!(
            enabled_barcode_payloads(&scanned, true),
            Some(&["https://example.com".to_string()][..])
        );
        assert_eq!(enabled_barcode_payloads(&scanned, false), None);
        assert_eq!(
            enabled_barcode_payloads(&image(Some(Vec::new())), true),
            None
        );
        assert_eq!(enabled_barcode_payloads(&image(None), true), None);
    }

    #[test]
    fn barcode_row_text_flattens_multiline_payloads_before_joining() {
        let _session = crate::clipboard::shared_storage_session();
        let payloads = vec![
            "BEGIN:VCARD\nFN:Ada\r\nEND:VCARD".to_string(),
            "https://example.com".to_string(),
        ];
        assert_eq!(
            barcode_row_text_for_payloads(&payloads),
            "BEGIN:VCARD FN:Ada  END:VCARD · https://example.com"
        );
    }

    #[test]
    fn scan_lifecycle_accepts_only_the_same_generation_epoch_and_enabled_scan() {
        let _session = crate::clipboard::shared_storage_session();
        assert!(barcode_scan_result_applicable(2, 2, 3, 3, 4, 4, true));
        assert!(!barcode_scan_result_applicable(1, 2, 3, 3, 4, 4, true));
        assert!(!barcode_scan_result_applicable(2, 2, 2, 3, 4, 4, true));
        assert!(!barcode_scan_result_applicable(2, 2, 3, 3, 4, 4, false));
        assert!(!barcode_scan_result_applicable(2, 2, 3, 3, 3, 4, true));
    }

    #[test]
    fn detail_refresh_uses_the_rendered_entry_identity_after_reordering() {
        let _session = crate::clipboard::shared_storage_session();
        let image = |hash| ClipEntry {
            text: String::new(),
            image: Some(ImageEntry {
                uti: "public.png".to_string(),
                hash,
                data_path: std::path::PathBuf::new(),
                preview_png: Arc::new(vec![1]),
                source_path: None,
                barcode_payloads: None,
            }),
            rich: None,
            pinned: false,
            source_app: String::new(),
            source_key: String::new(),
            copied_at: None,
        };
        let rendered_a = image(7);
        let reordered_history = vec![image(8), image(7)];
        let mut changed = HashSet::new();
        changed.insert(7);
        let refresh = barcode_scan_detail_entry_to_refresh(
            &reordered_history,
            true,
            Some(&rendered_a),
            &changed,
        )
        .expect("A's completion may refresh A's rendered detail");
        assert_eq!(refresh.image.as_ref().unwrap().hash, 7);

        let mut unrelated = HashSet::new();
        unrelated.insert(8);
        assert!(
            barcode_scan_detail_entry_to_refresh(
                &reordered_history,
                true,
                Some(&rendered_a),
                &unrelated,
            )
            .is_none(),
            "B's completion must not repaint the detail merely because B moved to the selection row"
        );
        assert!(barcode_scan_detail_entry_to_refresh(
            &reordered_history,
            false,
            Some(&rendered_a),
            &changed,
        )
        .is_none());
        assert!(
            barcode_scan_detail_entry_to_refresh(&reordered_history, true, None, &changed)
                .is_none()
        );
    }

    #[test]
    fn scan_byte_budget_admits_only_within_the_cap() {
        let _session = crate::clipboard::shared_storage_session();
        assert!(barcode_scan_byte_budget_admits(0, 1024));
        assert!(barcode_scan_byte_budget_admits(
            BARCODE_SCAN_PENDING_BYTES_BUDGET - 1,
            1
        ));
        assert!(!barcode_scan_byte_budget_admits(
            BARCODE_SCAN_PENDING_BYTES_BUDGET,
            1
        ));
    }

    #[test]
    fn disabling_recognition_invalidates_scans_queued_before_the_boundary() {
        let _session = crate::clipboard::shared_storage_session();
        let before = barcode_recognition_generation();
        note_barcode_recognition_disabled();
        let after = barcode_recognition_generation();
        assert_eq!(after, before + 1);
        assert!(!barcode_scan_result_applicable(
            2, 2, 3, 3, before, after, true
        ));
        assert!(barcode_scan_result_applicable(
            2, 2, 3, 3, after, after, true
        ));
    }

    #[test]
    fn scan_inflight_keys_distinguish_recognition_generations() {
        let _session = crate::clipboard::shared_storage_session();
        let old = barcode_scan_inflight_key(7, 2, 3, 4);
        let new = barcode_scan_inflight_key(7, 2, 3, 5);
        assert_ne!(old, new);
        assert_eq!(old, barcode_scan_inflight_key(7, 2, 3, 4));
    }

    #[test]
    fn scan_results_fill_unscanned_matching_entries_without_overwriting() {
        let _session = crate::clipboard::shared_storage_session();
        let image = |hash, payloads: Option<Vec<String>>, source_path: Option<&str>| ClipEntry {
            text: String::new(),
            image: Some(ImageEntry {
                uti: "public.png".to_string(),
                hash,
                data_path: std::path::PathBuf::new(),
                preview_png: Arc::new(vec![1]),
                source_path: source_path.map(str::to_string),
                barcode_payloads: payloads,
            }),
            rich: None,
            pinned: false,
            source_app: String::new(),
            source_key: String::new(),
            copied_at: None,
        };
        let scan = vec!["https://example.com".to_string()];
        let existing = vec!["https://existing.example".to_string()];
        let mut history = vec![
            image(7, None, None),
            image(7, None, Some("/tmp/qr.png")),
            image(8, None, None),
            image(7, Some(existing.clone()), None),
        ];

        assert!(apply_barcode_payloads_to_history(&mut history, 7, &scan));
        assert_eq!(
            history[0].image.as_ref().unwrap().barcode_payloads,
            Some(scan.clone())
        );
        assert_eq!(
            history[1].image.as_ref().unwrap().barcode_payloads,
            Some(scan.clone()),
            "the result is content-derived, so a file entry with the same bytes adopts it too"
        );
        assert_eq!(history[2].image.as_ref().unwrap().barcode_payloads, None);
        assert_eq!(
            history[3].image.as_ref().unwrap().barcode_payloads,
            Some(existing),
            "an existing scan wins over a later empty/disabled/failed rescan path"
        );
        assert!(!apply_barcode_payloads_to_history(&mut history, 7, &scan));
    }

    #[test]
    fn vision_scans_a_real_qr_png_locally() {
        let _session = crate::clipboard::shared_storage_session();
        let png = include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/qr-link.png"
        ));
        let payloads = unsafe { scan_qr_payloads(png) }.expect("Vision should scan a valid PNG");
        assert_eq!(payloads, vec!["https://example.com/qr-test".to_string()]);
    }
}
