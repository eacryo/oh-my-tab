//! Clipboard subsystem · pasteboard: pasteboard reads and writes.

use super::*;
use objc2::rc::Retained;

/// Read the pasteboard's text, and -- only when the whole copy is ONE pasteboard item -- that item's
/// own rich representation.
///
/// The pasteboard-level `stringForType:` concatenates the text of every item, while the
/// pasteboard-level `dataForType:` takes the first item that provides the type. Pairing those two
/// would show the user one text and paste another item's formatting, so a multi-item copy keeps the
/// existing text-only behaviour and only a single-item copy can carry a payload.
pub(super) type RichPayload = (RichFormat, Vec<u8>);

pub(super) unsafe fn read_pasteboard_text_with_rich(
    read_payload: bool,
) -> Option<(String, Option<RichPayload>)> {
    let pb: *mut AnyObject = msg_send![class!(NSPasteboard), generalPasteboard];
    if pb.is_null() {
        return None;
    }
    let item = single_pasteboard_item(pb);
    let text = match item {
        Some(item) => string_for_type(item, NSPASTEBOARD_TYPE_STRING),
        None => string_for_type(pb, NSPASTEBOARD_TYPE_STRING),
    }?;
    let rich = item
        .filter(|_| read_payload)
        .and_then(|item| item_rich_payload(item));
    Some((text, rich))
}

/// Whether a copy's text may be paired with one item's rich payload.
///
/// Only a single-item copy can: the pasteboard-level string concatenates every item's text, so a
/// multi-item copy's text has no single counterpart, and pairing it with the first item that offers
/// RTF would paste another item's formatting.
fn pairs_rich_with_text(item_count: usize) -> bool {
    item_count == 1
}

/// The pasteboard's only item, or `None` when the copy has zero or several.
unsafe fn single_pasteboard_item(pb: *mut AnyObject) -> Option<*mut AnyObject> {
    // `pasteboardItems`, not `items`: NSPasteboard has no `-items` method, and sending it traps
    // inside the poll callback and aborts the process.
    let items: *mut AnyObject = msg_send![pb, pasteboardItems];
    if items.is_null() {
        return None;
    }
    let count: usize = msg_send![items, count];
    if !pairs_rich_with_text(count) {
        return None;
    }
    let item: *mut AnyObject = msg_send![items, objectAtIndex: 0usize];
    (!item.is_null()).then_some(item)
}

unsafe fn string_for_type(source: *mut AnyObject, uti: &str) -> Option<String> {
    let type_ns = make_nsstring(uti);
    let value: *mut AnyObject = msg_send![source, stringForType: type_ns];
    CFRelease(type_ns as *const c_void);
    if value.is_null() {
        None
    } else {
        Some(nsstring_to_rust(value))
    }
}

/// One item's rich payload: RTF first (the richest format native apps exchange), then HTML.
///
/// The bound is applied to the AppKit object's reported length BEFORE the bytes are copied, so an
/// oversized copy costs no allocation here; a type that is over the bound or unreadable is skipped
/// and the next one is tried. Logs carry the type and the size, never the content.
unsafe fn item_rich_payload(item: *mut AnyObject) -> Option<RichPayload> {
    for (format, uti) in [
        (RichFormat::Rtf, NSPASTEBOARD_TYPE_RTF),
        (RichFormat::Html, NSPASTEBOARD_TYPE_HTML),
    ] {
        let type_ns = make_nsstring(uti);
        let data: *mut AnyObject = msg_send![item, dataForType: type_ns];
        CFRelease(type_ns as *const c_void);
        if data.is_null() {
            continue;
        }
        let len: usize = msg_send![data, length];
        if len == 0 || len > MAX_RICH_PAYLOAD_BYTES {
            log_debug!(
                "[clip] rich payload skipped: type={} bytes={} bound={}",
                uti,
                len,
                MAX_RICH_PAYLOAD_BYTES
            );
            continue;
        }
        let ptr: *const c_void = msg_send![data, bytes];
        if ptr.is_null() {
            continue;
        }
        let bytes = std::slice::from_raw_parts(ptr as *const u8, len).to_vec();
        return Some((format, bytes));
    }
    None
}

/// The nspasteboard.org marker naming the application that produced the content, as a UTF-8
/// bundle identifier. It exists for the case where the writer is not the frontmost app.
pub(super) const NSPASTEBOARD_SOURCE_TYPE: &str = "org.nspasteboard.source";

/// A plausible bundle identifier: non-empty, bounded, and limited to the character set bundle
/// identifiers use. The value is self-reported by the writing application, so a malformed or
/// hostile string must never be able to influence the frontmost-app verdict -- it is rejected
/// here and simply ignored by the caller.
pub(super) fn valid_source_bundle_id(value: &str) -> Option<&str> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.len() > 255 {
        return None;
    }
    let valid = trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
    valid.then_some(trimmed)
}

/// The copier named by `org.nspasteboard.source`, when the pasteboard carries a well-formed one.
pub(super) unsafe fn declared_source_bundle_id() -> Option<String> {
    let pb: *mut AnyObject = msg_send![class!(NSPasteboard), generalPasteboard];
    if pb.is_null() {
        return None;
    }
    let type_ns = make_nsstring(NSPASTEBOARD_SOURCE_TYPE);
    let s: *mut AnyObject = msg_send![pb, stringForType: type_ns];
    CFRelease(type_ns as *const c_void);
    if s.is_null() {
        return None;
    }
    valid_source_bundle_id(&nsstring_to_rust(s)).map(str::to_string)
}

/// Preview max edge (px): thumbnails display at ~64pt, 480px is plenty; no matter the
/// source size, only this small preview stays in memory -- the original bytes live on
/// disk.
pub(super) const PREVIEW_MAX_DIM: f64 = 480.0;

/// Decode arbitrary image bytes into a DOWNSAMPLED PNG preview (for the thumbnail; None
/// on failure). Animations (GIF/WebP) yield their first frame; sources larger than
/// PREVIEW_MAX_DIM are scaled down proportionally before encoding.
/// Image bytes -> a downsampled PNG (longest edge <= max_dim). Same scaling pipeline as the
/// thumbnail drawing.
pub(super) unsafe fn any_image_to_scaled_png(bytes: &[u8], max_dim: f64) -> Option<Vec<u8>> {
    // The pool drains the autoreleased NSData/TIFF/rep/PNG temporaries per call: the detail
    // worker thread has no run loop to drain them, and a history load converts many images
    // in one main-thread turn. Each one holds a full-size copy of the image.
    objc2::rc::autoreleasepool(|_| any_image_to_scaled_png_inner(bytes, max_dim))
}

unsafe fn any_image_to_scaled_png_inner(bytes: &[u8], max_dim: f64) -> Option<Vec<u8>> {
    // NSImage -> (lockFocus scale when needed) -> TIFFRepresentation -> NSBitmapImageRep ->
    // PNG (4). The same scaling pipeline as the thumbnail drawing.
    let data: *mut AnyObject = msg_send![
        class!(NSData),
        dataWithBytes: bytes.as_ptr() as *const c_void,
        length: bytes.len()
    ];
    // alloc/init return +1 objects the pool does not own. `Retained` releases them on every
    // return path; leaking `img` kept the source bytes and the full-size decode alive per copy.
    let img: *mut AnyObject = msg_send![class!(NSImage), alloc];
    let img: *mut AnyObject = msg_send![img, initWithData: data];
    let img: Retained<AnyObject> = Retained::from_raw(img)?;
    let src_size: NSSize = msg_send![&*img, size];
    let (w, h) = (src_size.width, src_size.height);
    // Only draw into a scaled target when downsampling is needed; small sources are used
    // as-is, skipping the extra pass.
    let source: Retained<AnyObject> = if w > max_dim || h > max_dim {
        let scale = (max_dim / w).min(max_dim / h);
        let (tw, th) = (w * scale, h * scale);
        let target: *mut AnyObject = msg_send![class!(NSImage), alloc];
        let target: *mut AnyObject = msg_send![target, initWithSize: NSSize::new(tw, th)];
        let target: Retained<AnyObject> = Retained::from_raw(target)?;
        let _: () = msg_send![&*target, lockFocus];
        let dst = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(tw, th));
        let src = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(0.0, 0.0));
        let op: usize = 1; // NSCompositingOperationCopy
        let _: () = msg_send![
            &*img,
            drawInRect: dst,
            fromRect: src,
            operation: op,
            fraction: 1.0f64
        ];
        let _: () = msg_send![&*target, unlockFocus];
        target
    } else {
        img
    };
    let tiff: *mut AnyObject = msg_send![&*source, TIFFRepresentation];
    if tiff.is_null() {
        return None;
    }
    let rep: *mut AnyObject = msg_send![class!(NSBitmapImageRep), imageRepWithData: tiff];
    if rep.is_null() {
        return None;
    }
    let png: *mut AnyObject =
        msg_send![rep, representationUsingType: 4u64, properties: std::ptr::null::<AnyObject>()];
    if png.is_null() {
        return None;
    }
    let len: usize = msg_send![png, length];
    let ptr: *const c_void = msg_send![png, bytes];
    if ptr.is_null() || len == 0 {
        return None;
    }
    Some(std::slice::from_raw_parts(ptr as *const u8, len).to_vec())
}

/// Bytes -> thumbnail PNG (<= 480px).
pub(super) unsafe fn any_image_to_preview_png(bytes: &[u8]) -> Option<Vec<u8>> {
    any_image_to_scaled_png(bytes, PREVIEW_MAX_DIM)
}

/// Pasteboard image type probe order (load-bearing; do NOT reorder casually):
/// **animation-capable originals (GIF/WebP) first** -- when an app copies an animated
/// GIF, the pasteboard usually carries BOTH the original animated bytes AND a static
/// re-encode (PNG/JPEG/TIFF); we must take the animated original, otherwise the history
/// holds a static frame and the history-picker summon stops animating (while the system Cmd+V
/// still pastes the animation from the untouched pasteboard). Static formats follow in
/// fidelity order: PNG (lossless) > JPEG (lossy) > HEIC > BMP; TIFF is last -- it is the
/// generic static fallback almost every macOS app carries (NSImagePboardType). A type
/// whose data fails to decode as a preview is skipped (the same image is usually also
/// available as TIFF).
pub(super) const PASTEBOARD_IMAGE_UTIS: &[&str] = &[
    NSPASTEBOARD_TYPE_GIF,
    NSPASTEBOARD_TYPE_GIF_ALIAS,
    NSPASTEBOARD_TYPE_WEBP,
    NSPASTEBOARD_TYPE_PNG,
    NSPASTEBOARD_TYPE_JPEG,
    NSPASTEBOARD_TYPE_HEIC,
    NSPASTEBOARD_TYPE_BMP,
    NSPASTEBOARD_TYPE_TIFF,
];

/// Pick the preferred UTI from the types actually present on the pasteboard, following
/// PASTEBOARD_IMAGE_UTIS' priority. Pure, unit-tested (the order and the GIF alias are
/// pinned here).
pub(super) fn preferred_uti(present: &[&str]) -> Option<&'static str> {
    PASTEBOARD_IMAGE_UTIS
        .iter()
        .find(|uti| present.contains(uti))
        .copied()
}

/// Sensitive/transient pasteboard markers (the nspasteboard.org "Securing Copy"
/// protocol): content carrying these markers is NEVER recorded (not in memory, not on
/// disk) -- password managers (1Password et al.) stamp ConcealedType when copying
/// passwords so clipboard historians skip them. Same handling as Maccy.
pub(super) const SENSITIVE_PASTEBOARD_TYPES: &[&str] = &[
    "org.nspasteboard.TransientType",
    "org.nspasteboard.ConcealedType",
    "org.nspasteboard.AutoGeneratedType",
    // The pre-2013 vendor markers for transient content, listed by nspasteboard.org. Apps that
    // predate the universal types still use only these, so honouring the standards alone would
    // record their snippet expansions and macro output.
    "com.typeit4me.clipping",
    "de.petermaurer.TransientPasteboardType",
    // Typinator's marker is a literal phrase rather than a reverse-DNS identifier.
    "Pasteboard generator type",
    "com.agilebits.onepassword",
    // NOTE: com.apple.is-remote-clipboard (Handoff) is deliberately absent: that content was
    // copied by the user on another device, so it belongs in the history.
];

/// The marker type for our own paste write-backs: `paste_at` stamps it after writing the
/// content back, so the poll can tell "this is OUR write-back" apart from a genuine new
/// copy. When `clipboard.move_used_to_top` is off, a changeCount bump carrying this
/// marker is skipped (pasting does not reorder the history); a real copy clears the
/// pasteboard and thus the marker, so it is never affected. Same approach as Maccy's
/// `org.p0deje.Maccy` marker; harmless to other apps.
pub(super) const PASTE_MARKER_TYPE: &str = "org.oh-my-tab.paste";

/// Whether the pasteboard carries our own paste marker (stringForType: non-nil).
pub(super) unsafe fn pasteboard_has_paste_marker() -> bool {
    let pb: *mut AnyObject = msg_send![class!(NSPasteboard), generalPasteboard];
    if pb.is_null() {
        return false;
    }
    let type_ns = make_nsstring(PASTE_MARKER_TYPE);
    let s: *mut AnyObject = msg_send![pb, stringForType: type_ns];
    CFRelease(type_ns as *const c_void);
    !s.is_null()
}

/// Stamp the pasteboard with our own paste marker (called after a write-back).
pub(super) unsafe fn stamp_paste_marker(pb: *mut AnyObject) {
    let type_ns = make_nsstring(PASTE_MARKER_TYPE);
    let v = make_nsstring("1");
    let _: bool = msg_send![pb, setString: v, forType: type_ns];
    CFRelease(type_ns as *const c_void);
    CFRelease(v as *const c_void);
}

/// next poll after settings are saved).
pub(super) fn move_used_to_top() -> bool {
    CONFIG
        .read()
        .map(|c| c.clipboard.move_used_to_top)
        .unwrap_or(true)
}

/// Whether "delete after paste" is on (read live from CONFIG; takes effect immediately
/// after settings are saved).
pub(super) fn delete_after_paste() -> bool {
    CONFIG
        .read()
        .map(|c| c.clipboard.delete_after_paste)
        .unwrap_or(false)
}

/// Whether to clear the current system pasteboard after a one-shot paste (depends on
/// delete_after_paste).
pub(super) fn clear_system_pasteboard_after_paste() -> bool {
    CONFIG
        .read()
        .map(|c| c.clipboard.delete_after_paste && c.clipboard.clear_system_pasteboard_after_paste)
        .unwrap_or(false)
}

/// Whether this changeCount bump should be skipped: "move used to top" is off AND the
/// pasteboard carries our paste marker (the change is our own write-back, not a new
/// copy). Pure, unit-tested.
pub(super) fn should_skip_paste_writeback(toggle: bool, has_marker: bool) -> bool {
    !toggle && has_marker
}

/// Whether the pasteboard carries a sensitive marker (probed in one
/// availableTypeFromArray: call).
pub(super) unsafe fn pasteboard_has_sensitive_marker() -> bool {
    let pb: *mut AnyObject = msg_send![class!(NSPasteboard), generalPasteboard];
    if pb.is_null() {
        return false;
    }
    // Must use alloc+init (owned, +1): `[NSArray array]` returns a +0 autoreleased
    // object, and CFRelease on it over-releases and crashes.
    let array: *mut AnyObject = msg_send![class!(NSMutableArray), alloc];
    let array: *mut AnyObject = msg_send![array, init];
    for t in SENSITIVE_PASTEBOARD_TYPES {
        let t_ns = make_nsstring(t);
        let _: () = msg_send![array, addObject: t_ns];
        CFRelease(t_ns as *const c_void);
    }
    let hit: *mut AnyObject = msg_send![pb, availableTypeFromArray: array];
    CFRelease(array as *const c_void);
    !hit.is_null()
}

/// Read the pasteboard's image: the original-format bytes verbatim -> hashed and written
/// to the disk cache -> a downsampled PNG preview (None when absent, undecodable, or the
/// cache write fails).
pub(super) unsafe fn read_pasteboard_image() -> Option<(ImageEntry, PendingCacheWrite)> {
    let pb: *mut AnyObject = msg_send![class!(NSPasteboard), generalPasteboard];
    if pb.is_null() {
        return None;
    }
    // NSData -> bytes: dataForType: returns NSData; grab bytes/length into a Rust Vec.
    let bytes_for_type = |t: &str| -> Option<Vec<u8>> {
        let type_ns = make_nsstring(t);
        let data: *mut AnyObject = msg_send![pb, dataForType: type_ns];
        CFRelease(type_ns as *const c_void);
        if data.is_null() {
            return None;
        }
        let len: usize = msg_send![data, length];
        let ptr: *const c_void = msg_send![data, bytes];
        if ptr.is_null() || len == 0 {
            return None;
        }
        Some(std::slice::from_raw_parts(ptr as *const u8, len).to_vec())
    };
    let has_type = |types: *mut AnyObject, t: &str| -> bool {
        if types.is_null() {
            return false;
        }
        let type_ns = make_nsstring(t);
        let present: bool = msg_send![types, containsObject: type_ns];
        CFRelease(type_ns as *const c_void);
        present
    };
    // Fetch the pasteboard's type array ONCE (previously re-fetched for every candidate UTI).
    let types: *mut AnyObject = msg_send![pb, types];
    // Collect the types actually present (in priority order), then try them one by one:
    // animation-capable originals win; a type whose data fails to decode is skipped (the
    // same image is usually also available as TIFF).
    let mut present: Vec<&str> = PASTEBOARD_IMAGE_UTIS
        .iter()
        .copied()
        .filter(|uti| has_type(types, uti))
        .collect();
    while let Some(uti) = preferred_uti(&present) {
        present.retain(|u| *u != uti);
        // A type advertised in `types` can still yield nil from dataForType: (lazy/promised
        // data); skip to the next candidate instead of panicking.
        let Some(data) = bytes_for_type(uti) else {
            continue;
        };
        let Some(preview_png) = any_image_to_preview_png(&data) else {
            continue;
        };
        let hash = fnv1a64(&data);
        let preview_png = Arc::new(preview_png);
        // The disk write is DEFERRED: the caller commits it only after the capture's changeCount
        // boundary holds, so content another process swapped in mid-read never reaches the cache.
        let pending = PendingCacheWrite::Data {
            hash,
            bytes: Arc::new(data),
            preview: preview_png.clone(),
        };
        return Some((
            ImageEntry {
                uti: uti.to_string(),
                hash,
                data_path: clip_image_path(hash),
                preview_png,
                source_path: None,
                // Recognition is asynchronous: the capture boundary and history insert must not
                // wait for Vision. A completed scan fills this field later.
                barcode_payloads: None,
            },
            pending,
        ));
    }
    None
}

/// Whether QR recognition is enabled (read live from CONFIG). Recognition itself stays local:
/// it uses the system Vision framework on bytes already captured by the clipboard history.
pub(super) fn recognize_qr_codes() -> bool {
    CONFIG
        .read()
        .map(|c| c.clipboard.recognize_qr_codes)
        .unwrap_or(true)
}

/// A cache write that belongs to a capture still being validated.
///
/// The pasteboard can be replaced by another process between the moment a capture notices a
/// change and the moment its payload has been read. Committing the cache write (or the history
/// entry) before the changeCount is re-checked would mix two different copies, so the reads return
/// the pending write and the caller commits it only after the boundary holds.
pub(super) enum PendingCacheWrite {
    Data {
        hash: u64,
        bytes: Arc<Vec<u8>>,
        preview: Arc<Vec<u8>>,
    },
    FilePreview {
        hash: u64,
        bytes: Arc<Vec<u8>>,
        preview: Arc<Vec<u8>>,
        path: String,
    },
}

impl PendingCacheWrite {
    /// Queue the write on the image-cache worker. Called only after the capture boundary holds.
    pub(super) fn commit(self) {
        match self {
            Self::Data {
                hash,
                bytes,
                preview,
            } => {
                schedule_image_cache_write(hash, Some(bytes.clone()), preview, None, true);
                schedule_barcode_scan(hash, Some(bytes));
            }
            Self::FilePreview {
                hash,
                bytes,
                preview,
                path,
            } => {
                schedule_image_cache_write(hash, None, preview, Some(path), false);
                schedule_barcode_scan(hash, Some(bytes));
            }
        }
    }
}

/// File extension -> pasteboard UTI mapping (the single image-format list; tests cover it).
pub(super) fn ext_to_uti(path: &str) -> Option<&'static str> {
    let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some(NSPASTEBOARD_TYPE_PNG),
        "jpg" | "jpeg" => Some(NSPASTEBOARD_TYPE_JPEG),
        "gif" => Some(NSPASTEBOARD_TYPE_GIF),
        "tiff" | "tif" => Some(NSPASTEBOARD_TYPE_TIFF),
        "webp" => Some(NSPASTEBOARD_TYPE_WEBP),
        "heic" | "heif" => Some(NSPASTEBOARD_TYPE_HEIC),
        "bmp" => Some(NSPASTEBOARD_TYPE_BMP),
        _ => None,
    }
}

/// Whether a file extension denotes an image.
#[cfg(test)]
pub(super) fn is_image_extension(path: &str) -> bool {
    ext_to_uti(path).is_some()
}

/// Whether the pasteboard carries a file-copy marker (public.file-url present). On a
/// file copy (including multi-file selections) the text is just the filename(s) and
/// must never be recorded as plain text.
pub(super) unsafe fn pasteboard_has_file_url() -> bool {
    let pb: *mut AnyObject = msg_send![class!(NSPasteboard), generalPasteboard];
    if pb.is_null() {
        return false;
    }
    let url_type = make_nsstring("public.file-url");
    let url_str_obj: *mut AnyObject = msg_send![pb, stringForType: url_type];
    CFRelease(url_type as *const c_void);
    // stringForType: returns an autoreleased object; no manual release (same as file_copy_image).
    !url_str_obj.is_null()
}

/// An image-FILE copy (Cmd+C on an image file in Finder): the pasteboard carries only the
/// filename as text plus a `public.file-url`. Recognition: a file-url exists AND the text
/// is exactly that file's name -- then it is a FILE copy: the file is read ONCE
/// (transiently) to compute a content hash and decode a first-frame thumbnail preview,
/// then the bytes are DISCARDED after the bounded QR scan handoff (no data-cache write, no
/// persistent shadow copy; pasting still restores `public.file-url`, the reference semantics of
/// Windows Win+V / Maccy). The content hash enables CONTENT dedup: a file and its Finder
/// duplicate (different paths, identical bytes) collapse into one entry. Pasting restores
/// `public.file-url` and the target app reads the original file on demand; a deleted or
/// moved source makes the entry unpastable (no shadow copy -- the accepted tradeoff). The
/// row shows the thumbnail preview; `text` holds the filename so entries are searchable.
/// A read failure -> None (fall back to the text path); a decode failure (corrupt file /
/// fake extension) degrades to a reference-only entry (hash=0, no preview, still
/// pasteable). Non-image files / text/name mismatch / multiple files -> None.
pub(super) unsafe fn file_copy_image(text: &str) -> Option<(ImageEntry, PendingCacheWrite)> {
    let pb: *mut AnyObject = msg_send![class!(NSPasteboard), generalPasteboard];
    if pb.is_null() {
        return None;
    }
    let url_type = make_nsstring("public.file-url");
    let url_str_obj: *mut AnyObject = msg_send![pb, stringForType: url_type];
    CFRelease(url_type as *const c_void);
    if url_str_obj.is_null() {
        return None;
    }
    let url: *mut AnyObject = msg_send![class!(NSURL), URLWithString: url_str_obj];
    if url.is_null() {
        return None;
    }
    let path_obj: *mut AnyObject = msg_send![url, path];
    if path_obj.is_null() {
        return None;
    }
    let path = nsstring_to_rust(path_obj);
    // The text must equal the file's name: otherwise it is a normal text copy that happens
    // to carry a file-url.
    let name = path.rsplit('/').next().unwrap_or("");
    if name != text {
        return None;
    }
    let uti = ext_to_uti(&path)?;
    // Read the file once (transient): the content hash is the content-dedup key, the first
    // frame becomes the thumbnail.
    let bytes = Arc::new(std::fs::read(&path).ok()?);
    let hash = fnv1a64(&bytes);
    let preview_png = Arc::new(unsafe { any_image_to_preview_png(&bytes) }.unwrap_or_default());
    // The preview is persisted ({hash}.preview) via the same background thread (preview only;
    // the original bytes stay uncached per the file-reference semantics; one transient Arc may
    // remain only until its bounded QR scan finishes). The write is deferred
    // until the caller has verified the capture boundary.
    let pending = PendingCacheWrite::FilePreview {
        hash,
        bytes,
        preview: preview_png.clone(),
        path: path.clone(),
    };
    Some((
        ImageEntry {
            uti: uti.to_string(),
            hash,
            data_path: std::path::PathBuf::new(),
            preview_png,
            source_path: Some(path),
            // Recognition is asynchronous for the same reason as data-image copies.
            barcode_payloads: None,
        },
        pending,
    ))
}
/// Write text back to the pasteboard (the paste path). This bumps changeCount; the next
/// poll reads this same text, but record_text's dedup (same as the top entry) skips it.
/// The own-paste marker is stamped too (so the poll can skip the change when "move used
/// entries to top" is off).
pub(super) unsafe fn write_pasteboard_text(text: &str, stamp_marker: bool) -> bool {
    let pb: *mut AnyObject = msg_send![class!(NSPasteboard), generalPasteboard];
    if pb.is_null() {
        return false;
    }
    // Standard write flow: clearContents first to take ownership, then setString -- calling
    // setString alone returned NO in practice (the Cmd+V then pasted the OLD clipboard
    // content). clearContents returns NSInteger (the new changeCount).
    let _: isize = msg_send![pb, clearContents];
    let type_ns = make_nsstring(NSPASTEBOARD_TYPE_STRING);
    let ns = make_nsstring(text);
    let ok: bool = msg_send![pb, setString: ns, forType: type_ns];
    // The paste write-back stamps the marker (the poll must not re-record the paste as a
    // fresh copy / reorder history); a USER-INITIATED selection copy does NOT stamp it --
    // it is a genuine copy that should enter the history normally.
    if ok && stamp_marker {
        stamp_paste_marker(pb);
    }
    // Log metadata only, NEVER the clipboard text (privacy: it may be a password/body text).
    log_debug!(
        "[clip] write back {} chars (setString ok={}, stamp={})",
        text.chars().count(),
        ok,
        stamp_marker
    );
    CFRelease(type_ns as *const c_void);
    CFRelease(ns as *const c_void);
    ok
}

/// Write text back together with its rich representation, published as ONE pasteboard item.
///
/// Both representations must come from the same item, so a target that prefers RTF/HTML and a target
/// that only takes plain text both see the same copy. Published through `writeObjects:` after
/// `clearContents`, which returns the new change count the caller's paste path then verifies. A
/// failed publish leaves nothing of ours on the pasteboard; the caller falls back to the plain write.
pub(super) unsafe fn write_pasteboard_text_with_rich(
    text: &str,
    payload: &[u8],
    format: RichFormat,
    stamp_marker: bool,
) -> bool {
    let pb: *mut AnyObject = msg_send![class!(NSPasteboard), generalPasteboard];
    if pb.is_null() || payload.is_empty() || payload.len() > MAX_RICH_PAYLOAD_BYTES {
        return false;
    }
    let item: *mut AnyObject = msg_send![class!(NSPasteboardItem), new];
    if item.is_null() {
        return false;
    }
    let text_type = make_nsstring(NSPASTEBOARD_TYPE_STRING);
    let text_value = make_nsstring(text);
    let text_ok: bool = msg_send![item, setString: text_value, forType: text_type];
    CFRelease(text_type as *const c_void);
    CFRelease(text_value as *const c_void);
    let rich_type = make_nsstring(format.pasteboard_type());
    let data: *mut AnyObject = msg_send![
        class!(NSData),
        dataWithBytes: payload.as_ptr() as *const c_void,
        length: payload.len()
    ];
    let rich_ok: bool = msg_send![item, setData: data, forType: rich_type];
    CFRelease(rich_type as *const c_void);
    // The marker is what stops the poll from treating this publish as a fresh copy. It must actually
    // be on the item: a write that could not carry it is refused rather than silently mis-recorded.
    let mut marker_ok = !stamp_marker;
    if stamp_marker {
        let marker_type = make_nsstring(PASTE_MARKER_TYPE);
        let marker_value = make_nsstring("1");
        marker_ok = msg_send![item, setString: marker_value, forType: marker_type];
        CFRelease(marker_type as *const c_void);
        CFRelease(marker_value as *const c_void);
    }
    let mut ok = false;
    if text_ok && rich_ok && marker_ok {
        let array: *mut AnyObject = msg_send![class!(NSArray), arrayWithObject: item];
        let _: isize = msg_send![pb, clearContents];
        ok = msg_send![pb, writeObjects: array];
    }
    release_obj(item);
    log_debug!(
        "[clip] write back {} chars + {} payload ({} bytes, ok={})",
        text.chars().count(),
        format.label(),
        payload.len(),
        ok
    );
    ok
}

/// Whether a paste must be refused up front, with a notice the user can actually see. An image
/// whose bytes cannot be produced (no cache file, nothing pending) would otherwise paste nothing at
/// all; the caller shows the notice BEFORE hiding the picker, because the toast lives inside it.
/// Pure, unit-tested.
pub(super) fn paste_refused_with_notice(kind_is_image: bool, bytes_available: bool) -> bool {
    kind_is_image && !bytes_available
}

/// Write an image back to the pasteboard in its ORIGINAL format (the image paste path).
/// Same clearContents then setData flow; the UTI is the entry's original type -- a JPG
/// pastes back as JPG, an animated GIF as a GIF, never a blanket PNG re-encode. The
/// original bytes are read back from the disk cache at paste time (never held in memory);
/// a cache miss returns false and the caller must skip the synthesized Cmd+V so the OLD
/// pasteboard content is not pasted.
pub(super) unsafe fn write_pasteboard_image(entry: &ImageEntry) -> bool {
    // Read the on-disk cache first; while the background write is still queued, fall back to
    // the in-memory pending bytes -- the async cache write must not break paste-right-after-copy.
    let Some(data) = image_bytes_for_hash(entry.hash) else {
        log_info!(
            "[clip] image cache miss on paste (hash={:016x}, uti={})",
            entry.hash,
            entry.uti
        );
        return false;
    };
    let pb: *mut AnyObject = msg_send![class!(NSPasteboard), generalPasteboard];
    if pb.is_null() {
        return false;
    }
    let _: isize = msg_send![pb, clearContents];
    let type_ns = make_nsstring(&entry.uti);
    let data_obj: *mut AnyObject = msg_send![
        class!(NSData),
        dataWithBytes: data.as_ptr() as *const c_void,
        length: data.len()
    ];
    let ok: bool = msg_send![pb, setData: data_obj, forType: type_ns];
    if ok {
        stamp_paste_marker(pb);
    }
    log_debug!(
        "[clip] write back image ({} bytes, uti={}, setData ok={})",
        data.len(),
        entry.uti,
        ok
    );
    CFRelease(type_ns as *const c_void);
    ok
}

/// Write a file copy back to the pasteboard (the file-copy paste path): restore
/// `public.file-url` + the filename text, matching Finder's native file copy -- pasting
/// into Finder duplicates the original file (GIF etc. untouched), pasting into a chat app
/// attaches the file; instead of pasting image data as a bare image (which Finder ignores
/// and some apps re-encode into PNG).
pub(super) unsafe fn write_pasteboard_file(path: &str) -> bool {
    let pb: *mut AnyObject = msg_send![class!(NSPasteboard), generalPasteboard];
    if pb.is_null() {
        return false;
    }
    let _: isize = msg_send![pb, clearContents];
    // The filename text (same string Finder puts on the pasteboard for a file copy).
    let name = path.rsplit('/').next().unwrap_or("");
    let name_ns = make_nsstring(name);
    let type_ns = make_nsstring(NSPASTEBOARD_TYPE_STRING);
    let name_ok: bool = msg_send![pb, setString: name_ns, forType: type_ns];
    CFRelease(type_ns as *const c_void);
    CFRelease(name_ns as *const c_void);
    // The file:// URL (written as both file-url and url for reader compatibility).
    let path_ns = make_nsstring(path);
    let url: *mut AnyObject = msg_send![class!(NSURL), fileURLWithPath: path_ns];
    CFRelease(path_ns as *const c_void);
    if url.is_null() {
        return false;
    }
    let abs: *mut AnyObject = msg_send![url, absoluteString];
    if abs.is_null() {
        return false;
    }
    let url_str = nsstring_to_rust(abs);
    let url_str_ns = make_nsstring(&url_str);
    let mut urls_ok = true;
    for uti in [NSPASTEBOARD_TYPE_FILE_URL, NSPASTEBOARD_TYPE_URL] {
        let type_ns = make_nsstring(uti);
        let ok: bool = msg_send![pb, setString: url_str_ns, forType: type_ns];
        urls_ok &= ok;
        CFRelease(type_ns as *const c_void);
    }
    CFRelease(url_str_ns as *const c_void);
    let ok = name_ok && urls_ok;
    if ok {
        stamp_paste_marker(pb);
    }
    log_debug!(
        "[clip] write back file (name ok={}, urls ok={})",
        name_ok,
        urls_ok
    );
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only a single-item copy can pair its text with its rich payload: the pasteboard-level string
    /// concatenates every item's text, so a multi-item copy has no single counterpart.
    #[test]
    fn only_a_single_item_copy_pairs_its_rich_payload() {
        let _session = crate::clipboard::shared_storage_session();
        assert!(pairs_rich_with_text(1));
        assert!(!pairs_rich_with_text(0));
        assert!(!pairs_rich_with_text(2));
        assert!(!pairs_rich_with_text(7));
    }

    /// An uncompressed 24-bit BMP whose pixels vary with `seed`, so no decoder cache can share
    /// one decode between calls.
    fn bmp(width: u32, height: u32, seed: u8) -> Vec<u8> {
        let row = (width * 3).div_ceil(4) * 4;
        let pixels = row * height;
        let mut out = Vec::with_capacity(54 + pixels as usize);
        out.extend_from_slice(b"BM");
        out.extend_from_slice(&(54 + pixels).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&54u32.to_le_bytes());
        out.extend_from_slice(&40u32.to_le_bytes());
        out.extend_from_slice(&(width as i32).to_le_bytes());
        out.extend_from_slice(&(height as i32).to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&24u16.to_le_bytes());
        out.extend_from_slice(&[0u8; 24]);
        out.extend((0..pixels).map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed)));
        out
    }

    /// Converting an image must not keep the source bytes or its full-size decode alive. Each
    /// 2400x2400 call held ~40MB before the fix (8 calls: ~320MB); the bound leaves room for
    /// allocator slack and the other tests running in this process.
    #[test]
    fn scaled_png_releases_the_source_image() {
        let _session = crate::clipboard::shared_storage_session();
        let footprint = || {
            crate::ffi::task_vm_info()
                .expect("task_vm_info")
                .phys_footprint
        };
        let images: Vec<Vec<u8>> = (0..9).map(|i| bmp(2400, 2400, i)).collect();
        let warm = unsafe { any_image_to_preview_png(&images[0]) }.expect("bmp decodes");
        assert!(!warm.is_empty());
        let before = footprint();
        for image in &images[1..] {
            assert!(unsafe { any_image_to_preview_png(image) }.is_some());
        }
        let grown = footprint().saturating_sub(before);
        assert!(
            grown < 96 * 1024 * 1024,
            "8 conversions grew the footprint by {} MB",
            grown / (1024 * 1024)
        );
    }
}
