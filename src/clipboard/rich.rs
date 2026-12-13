//! Clipboard subsystem · rich: the original RTF/HTML payload kept with a text entry.
//!
//! One sealed object per payload in the image cache directory, named `{sha256}.rich`; the history
//! file carries only the reference, because it is re-serialized on every change. The bytes are
//! written BEFORE the index that names them and reclaimed only after the reference is gone: an
//! orphan file is recoverable (the startup sweep removes it), a dangling reference is not.
//!
//! The identity is SHA-256 over the format tag and the bytes. It is not a 64-bit content hash: a
//! collision would make two different payloads share one object name, and the sealed file would
//! authenticate happily against the name while carrying the other entry's formatting.
//!
//! Nothing here renders or interprets the payload: it is stored and written back verbatim.

use super::*;
use sha2::{Digest, Sha256};

/// The largest payload kept with one entry.
///
/// The bound is checked on the AppKit object's `length` BEFORE the bytes are copied, and again when
/// a stored object is read back, so it describes what this app stores and holds in memory. It is a
/// policy bound, not a measurement: it comfortably fits a styled page of text, and a copy that
/// embeds images (RTF hex-encodes them) falls back to a text-only entry.
pub(super) const MAX_RICH_PAYLOAD_BYTES: usize = 256 * 1024;

/// The cache file for one payload.
pub(super) fn rich_path(hash: &str) -> std::path::PathBuf {
    clip_image_cache_dir().join(format!("{hash}.rich"))
}

/// The logical name inside the envelope. Binding the name to the content identity is what makes a
/// file moved to another payload's slot fail to open instead of decrypting into the wrong entry.
fn object_name(hash: &str) -> String {
    format!("{hash}.rich")
}

/// The payload's content identity: the format tag then the bytes, so the same bytes in two formats
/// are two objects.
pub(super) fn payload_identity(format: RichFormat, bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(format.label().as_bytes());
    hasher.update([0u8]);
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Store one payload and return the reference to record in the history.
///
/// `None` when the payload cannot be kept (empty, over the bound, or the session may not write): the
/// entry is then recorded text-only. The bytes go through the history's own sealed writer -- exclusive
/// temp file, write+sync, read-back authentication, then an atomic replace -- inside the cache write
/// lock, so this cannot interleave with a wipe or with a reclaim deleting the same object. An existing
/// object with the same identity is reused rather than rewritten.
///
/// The identity is registered as in flight until the entry that names it is recorded (`note_recorded`)
/// or a commit sees it referenced: a reclaim must never delete an object between "authenticated as
/// reusable" and "referenced by the history".
pub(super) fn store(format: RichFormat, bytes: &[u8]) -> Option<RichEntry> {
    if bytes.is_empty() || bytes.len() > MAX_RICH_PAYLOAD_BYTES {
        return None;
    }
    let hash = payload_identity(format, bytes);
    let path = rich_path(&hash);
    let key = storage::key()?;
    let _write = super::image_cache::cache_write_lock();
    let reusable = path.exists() && matches!(open_with_key(&key, &hash), RichObject::Ok(_));
    if !reusable {
        if !storage::writable() {
            return None;
        }
        let file_name = format!("{hash}.rich");
        if !super::persist::write_sealed_file(
            &clip_image_cache_dir(),
            &file_name,
            &object_name(&hash),
            ObjectKind::RichText,
            &key,
            bytes,
        ) {
            return None;
        }
    }
    // Still holding the cache lock: the identity is referenced again from this moment, so it must not
    // stay in the reclaim queue. A drain that got the lock first has either deleted the file (the reuse
    // check above would then have failed and the object rewritten) or skipped it.
    if let Ok(mut pending) = PENDING_RECLAIM.lock() {
        pending.remove(&hash);
    }
    if let Ok(mut in_flight) = IN_FLIGHT.lock() {
        in_flight.insert(hash.clone());
    }
    Some(RichEntry {
        format,
        hash,
        len: bytes.len() as u64,
        data_path: path,
    })
}

/// The identity a stored payload's entry now references, so a reclaim may consider it again.
pub(super) fn note_recorded(hash: &str) {
    if let Ok(mut in_flight) = IN_FLIGHT.lock() {
        in_flight.remove(hash);
    }
}

/// What reading one stored payload said.
pub(super) enum RichObject {
    /// The authenticated plaintext.
    Ok(Vec<u8>),
    /// No file: the payload was lost (a purged cache, a disk cleanup). The entry keeps its text.
    Missing,
    /// A file is there but does not read or authenticate: damage, or something else's object.
    Damaged,
}

/// Read and authenticate a stored payload with an explicit key.
///
/// The load worker verifies every reference with the key it will install on merge, so a damaged
/// payload blocks the load exactly as a damaged image object does instead of being silently
/// dropped and overwritten by the next save. The paste path uses [`load`], which degrades to a
/// plain-text paste.
pub(super) fn open_with_key(key: &MasterKey, hash: &str) -> RichObject {
    // The reference is parsed, not trusted: a name that is not a payload identity is damage.
    if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return RichObject::Damaged;
    }
    // Read through a bound, not the whole file: a damaged or foreign object must not be able to make
    // this app allocate an unbounded amount on the paste path.
    let limit = (MAX_RICH_PAYLOAD_BYTES + 4096) as u64;
    let bytes = {
        use std::io::Read;
        let mut file = match std::fs::File::open(rich_path(hash)) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return RichObject::Missing
            }
            Err(_) => return RichObject::Damaged,
        };
        let mut bytes = Vec::new();
        match file.by_ref().take(limit + 1).read_to_end(&mut bytes) {
            Ok(_) if bytes.len() as u64 <= limit => bytes,
            // Past the bound: not something this app's writer produced.
            Ok(_) => return RichObject::Damaged,
            Err(_) => return RichObject::Damaged,
        }
    };
    if bytes.len() > MAX_RICH_PAYLOAD_BYTES + 4096 {
        // The sealed envelope adds a small header; anything far past the bound did not come from
        // this app's writer.
        return RichObject::Damaged;
    }
    let object_id = object_id_for(&object_name(hash));
    match open(key, ObjectKind::RichText, &object_id, &bytes) {
        Ok(plain) if plain.len() <= MAX_RICH_PAYLOAD_BYTES => RichObject::Ok(plain),
        _ => RichObject::Damaged,
    }
}

/// Read a stored payload for pasting: `None` for a missing or damaged object, which makes the
/// paste fall back to text only.
pub(super) fn load(hash: &str) -> Option<Vec<u8>> {
    match open_with_key(&storage::key()?, hash) {
        RichObject::Ok(bytes) => Some(bytes),
        RichObject::Missing | RichObject::Damaged => None,
    }
}

/// Delete one payload's file. Missing is fine: the reference is what decides whether it is used.
pub(super) fn delete(hash: &str) -> bool {
    match std::fs::remove_file(rich_path(hash)) {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

/// Every payload identity the given history still references.
pub(super) fn referenced_hashes(history: &[ClipEntry]) -> HashSet<String> {
    history
        .iter()
        .filter_map(|entry| entry.rich.as_ref().map(|rich| rich.hash.clone()))
        .collect()
}

/// What must survive: the current history plus the picker's undo slot, which holds a deleted entry
/// for its undo window. Anything outside this set is an orphan the sweep may reclaim.
pub(super) fn retained_hashes(history: &[ClipEntry]) -> HashSet<String> {
    let mut hashes = referenced_hashes(history);
    if let Some(hash) = super::undo_rich_hash() {
        hashes.insert(hash);
    }
    hashes
}

/// Payloads whose last reference has left the in-memory history but whose removal is not safe yet.
///
/// The history file is written asynchronously; deleting a payload before that write lands would leave
/// the on-disk index naming a missing object, and a reload would lose the formatting. A payload is
/// therefore QUEUED here and only removed after a successful save (`commit_pending_reclaim`). A
/// failed save leaves the queue for the next one, so nothing is forgotten.
static PENDING_RECLAIM: LazyLock<Mutex<HashSet<String>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

/// Payload identities a `store` just produced and the history does not reference yet. A reclaim skips
/// them: the reference is on its way, and deleting the object under it would publish a dead one.
static IN_FLIGHT: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

/// Queue one payload whose last reference has left the history.
///
/// Used by the removal paths that already delete image files (expiry, trim, the clear buttons) and by
/// the cache sweep: the identity is re-checked against the history AND the undo slot, so a shared
/// payload -- or one the undo window still holds -- is not taken away from the entry that needs it.
pub(super) fn reclaim_hash(history: &[ClipEntry], hash: &str) {
    if retained_hashes(history).contains(hash) {
        return;
    }
    if let Ok(mut pending) = PENDING_RECLAIM.lock() {
        pending.insert(hash.to_string());
    }
}

/// Delete the queued payloads that the index this save just committed does not name.
///
/// `committed` is the snapshot the write actually put on disk, not the current in-memory history: a
/// later edit may already have released a payload that THIS index still names, and deleting it would
/// leave the on-disk index pointing at nothing (a reload would then lose the formatting). The live
/// history is checked as well, so a payload a just-recorded entry already references is never taken
/// away; the deletion runs under the cache write lock, which is the same lock `store` takes, so a
/// reuse authenticating the object cannot interleave with its deletion.
pub(super) fn commit_pending_reclaim(committed: &[ClipEntry]) {
    let committed_hashes = retained_hashes(committed);
    drain_queue(Some(&committed_hashes));
}

/// Delete every queued payload neither the given committed snapshot, nor the live history, nor an
/// in-flight `store` still names. Anything that could not be deleted goes back on the queue.
///
/// The facts are read ONE AFTER ANOTHER, never with two locks held, and in this order:
///
/// * the in-flight set first, the history second. `note_recorded` runs while the history lock is held,
///   so a handoff landing between the two reads is still seen by the first -- the identity is either in
///   the in-flight copy or in the history copy, never in neither.
/// * the cache write lock only for the deletion itself, AFTER both reads. The image-cache paths take the
///   history lock and then the cache lock, so holding the cache lock across the history read would
///   deadlock the main thread against a save.
fn drain_queue(committed: Option<&HashSet<String>>) {
    let in_flight: HashSet<String> = IN_FLIGHT
        .lock()
        .map(|in_flight| in_flight.iter().cloned().collect())
        .unwrap_or_default();
    let live: HashSet<String> = CLIP_HISTORY
        .lock()
        .map(|history| retained_hashes(&history))
        .unwrap_or_default();
    // The queue is drained INSIDE the cache lock, and `store` removes a reused identity from it inside
    // the same lock: that is what closes the window between "authenticated as reusable" and "referenced
    // by an entry" -- whichever of the two gets the lock first decides, and the other sees its result.
    let _write = super::image_cache::cache_write_lock();
    let queued: Vec<String> = match PENDING_RECLAIM.lock() {
        Ok(mut pending) => pending.drain().collect(),
        Err(_) => return,
    };
    for hash in queued {
        let referenced = !may_release(&hash, committed, &live, &in_flight);
        if !referenced && delete(&hash) {
            continue;
        }
        // Still named, or the delete failed: the candidate stays queued for the next drain rather than
        // being forgotten with its file on disk.
        if let Ok(mut pending) = PENDING_RECLAIM.lock() {
            pending.insert(hash);
        }
    }
}

/// Whether an identity is waiting in the reclaim queue. Test-only: the queue is process-wide, so an
/// assertion on it is only meaningful while the save consumer is paused (`persist::pause_consumer_for_tests`).
#[cfg(test)]
pub(super) fn pending_contains(hash: &str) -> bool {
    PENDING_RECLAIM
        .lock()
        .map(|pending| pending.contains(hash))
        .unwrap_or(false)
}

/// Whether one queued payload may be deleted: nothing still names it.
///
/// The three sources are the index this save committed, the live history, and the stores whose entry is
/// not recorded yet. Pure so the rule can be asserted without the process-wide queue.
pub(super) fn may_release(
    hash: &str,
    committed: Option<&HashSet<String>>,
    live: &HashSet<String>,
    in_flight: &HashSet<String>,
) -> bool {
    !in_flight.contains(hash)
        && !live.contains(hash)
        && !committed.is_some_and(|committed| committed.contains(hash))
}

/// Delete a payload that no entry references any more.
///
/// Called after the reference was dropped from the in-memory history: deleting before that would
/// leave the entry pointing at nothing, which is the one order that loses content the user can
/// still see.
pub(super) fn delete_if_unreferenced(history: &[ClipEntry], hash: &str) {
    reclaim_hash(history, hash);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(hash: &str) -> ClipEntry {
        ClipEntry {
            text: "x".to_string(),
            image: None,
            rich: Some(RichEntry {
                format: RichFormat::Rtf,
                hash: hash.to_string(),
                len: 3,
                data_path: rich_path(hash),
            }),
            pinned: false,
            source_app: String::new(),
            source_key: String::new(),
            copied_at: Some(1),
        }
    }

    #[test]
    fn the_identity_binds_the_format_and_the_bytes() {
        let _session = crate::clipboard::shared_storage_session();
        let rtf = payload_identity(RichFormat::Rtf, b"{\\rtf1 hi}");
        let html = payload_identity(RichFormat::Html, b"{\\rtf1 hi}");
        assert_ne!(rtf, html, "the same bytes in two formats are two objects");
        assert_eq!(rtf, payload_identity(RichFormat::Rtf, b"{\\rtf1 hi}"));
        assert_eq!(rtf.len(), 64);
        assert!(rtf.bytes().all(|b| b.is_ascii_hexdigit()));
    }

    #[test]
    fn a_payload_round_trips_through_the_sealed_object() {
        let _session = crate::clipboard::shared_storage_session();
        let payload = b"{\\rtf1\\b hello}";
        let stored = store(RichFormat::Rtf, payload).expect("a writable session stores it");
        assert_eq!(stored.len, payload.len() as u64);
        assert_eq!(stored.hash, payload_identity(RichFormat::Rtf, payload));
        assert!(stored.data_path.exists());
        assert_eq!(load(&stored.hash).as_deref(), Some(payload.as_slice()));
        delete(&stored.hash);
    }

    #[test]
    fn an_oversized_payload_is_not_stored() {
        let _session = crate::clipboard::shared_storage_session();
        let oversized = vec![b'x'; MAX_RICH_PAYLOAD_BYTES + 1];
        assert!(store(RichFormat::Html, &oversized).is_none());
        let at_the_bound = vec![b'x'; MAX_RICH_PAYLOAD_BYTES];
        let stored = store(RichFormat::Html, &at_the_bound).expect("the bound itself fits");
        delete(&stored.hash);
    }

    #[test]
    fn a_missing_object_is_missing_and_a_foreign_one_is_damaged() {
        let _session = crate::clipboard::shared_storage_session();
        let hash = "0".repeat(64);
        assert!(matches!(
            open_with_key(&keyring::test_key(), &hash),
            RichObject::Missing
        ));
        // A file that does not authenticate (here: not even an envelope) is damage, never "missing".
        std::fs::create_dir_all(clip_image_cache_dir()).ok();
        std::fs::write(rich_path(&hash), b"not a sealed object").unwrap();
        assert!(matches!(
            open_with_key(&keyring::test_key(), &hash),
            RichObject::Damaged
        ));
        delete(&hash);
    }

    #[test]
    fn a_reference_that_is_not_an_identity_is_damage() {
        let _session = crate::clipboard::shared_storage_session();
        assert!(matches!(
            open_with_key(&keyring::test_key(), "nope"),
            RichObject::Damaged
        ));
    }

    #[test]
    fn a_shared_payload_survives_until_its_last_reference_is_gone() {
        let _session = crate::clipboard::shared_storage_session();
        let stored = store(RichFormat::Rtf, b"shared bytes").expect("stores");
        let two_references = vec![entry(&stored.hash), entry(&stored.hash)];
        delete_if_unreferenced(&two_references, &stored.hash);
        assert!(
            rich_path(&stored.hash).exists(),
            "a payload another entry still references stays"
        );
        let one_reference = vec![entry(&stored.hash)];
        delete_if_unreferenced(&one_reference, &stored.hash);
        assert!(
            rich_path(&stored.hash).exists(),
            "one remaining reference is still a reference"
        );
        // The reference was just dropped from the history: nothing names the payload any more, so it
        // is queued -- and only a successful save removes the file (the index write is asynchronous).
        let no_references: Vec<ClipEntry> = Vec::new();
        delete_if_unreferenced(&no_references, &stored.hash);
        assert!(
            rich_path(&stored.hash).exists(),
            "queueing removes nothing before the commit"
        );
        // Membership of the process-wide queue is not asserted here (another test's drain can take the
        // candidate); the release RULE is pinned by `may_release`'s own test.
    }

    /// The release rule, asserted on its own: a payload goes only when the index this save committed,
    /// the live history and the in-flight stores all fail to name it. The committed snapshot is the
    /// point of the rule -- a later edit may already have released a payload that THIS index still
    /// names, and deleting it would leave the on-disk index pointing at nothing.
    #[test]
    fn the_release_rule_respects_the_committed_index_the_history_and_in_flight_stores() {
        let _session = crate::clipboard::shared_storage_session();
        let committed: HashSet<String> = ["committed".to_string()].into_iter().collect();
        let live: HashSet<String> = ["live".to_string()].into_iter().collect();
        let in_flight: HashSet<String> = ["pending".to_string()].into_iter().collect();
        assert!(
            !may_release("committed", Some(&committed), &live, &in_flight),
            "the index this save committed still names it"
        );
        assert!(
            !may_release("live", Some(&committed), &live, &in_flight),
            "a recorded entry still names it"
        );
        assert!(
            !may_release("pending", Some(&committed), &live, &in_flight),
            "a store's reference is on its way"
        );
        assert!(
            may_release("orphan", Some(&committed), &live, &in_flight),
            "nothing names it"
        );
        assert!(
            may_release("orphan", None, &live, &in_flight),
            "no committed snapshot yet: the other two still decide"
        );
    }

    /// The undo handoff: with the NEW slot installed, the shared payload is retained even though neither
    /// the history nor a committed index names it, and replacing the slot must NOT queue an object the new
    /// slot names.
    #[test]
    fn the_undo_slot_alone_retains_a_payload() {
        let _session = crate::clipboard::shared_storage_session();
        // The undo slot and the storage state are process-wide, so this takes the same lock the other
        // tests that manipulate them take, and releases the slot again before it returns.
        let _guard = super::super::storage::test_lock();
        super::super::storage::set_ready(super::super::keyring::test_key());
        let stored = store(RichFormat::Rtf, b"undo handoff").expect("stores");
        note_recorded(&stored.hash);
        let entry = || ClipEntry {
            text: "undo handoff".to_string(),
            image: None,
            rich: Some(stored.clone()),
            pinned: false,
            source_app: String::new(),
            source_key: String::new(),
            copied_at: Some(1),
        };
        // First deletion: the slot is the only thing naming the payload.
        super::notifications::remember_deleted_clipboard_entry(entry(), 0);
        assert!(
            retained_hashes(&[]).contains(&stored.hash),
            "the slot alone must protect the payload"
        );
        // Second deletion of the SAME content: the slot is replaced, and the shared object must stay
        // protected -- releasing the old slot must not QUEUE an object the new one names. The save
        // consumer is paused so the queue itself can be observed: the previous implementation queued
        // the object before installing the new slot, which this assertion catches.
        // Drain whatever save is already in flight BEFORE pausing: the pause only covers taking the next
        // snapshot, so a job taken earlier would otherwise still sweep the queue under the assertion.
        super::super::persist::flush_persist_worker_for_tests();
        let paused = super::super::persist::pause_consumer_for_tests();
        super::notifications::remember_deleted_clipboard_entry(entry(), 0);
        assert!(
            !pending_contains(&stored.hash),
            "the replacement must not queue the object the new slot names"
        );
        assert!(
            retained_hashes(&[]).contains(&stored.hash),
            "the replacement must not release the object the new slot names"
        );
        drop(paused);
        assert!(
            rich_path(&stored.hash).exists(),
            "the shared object survives the handoff"
        );
        super::notifications::discard_deleted_clipboard_entry();
    }

    #[test]
    fn the_reference_set_is_what_the_sweep_keeps() {
        let _session = crate::clipboard::shared_storage_session();
        let history = vec![entry("aaa"), entry("bbb")];
        let referenced = referenced_hashes(&history);
        assert!(referenced.contains("aaa") && referenced.contains("bbb"));
        assert!(!referenced.contains("ccc"));
    }
}
