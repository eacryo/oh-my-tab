use flume::{Receiver, Sender};
use std::borrow::Cow;
use std::ffi::{c_char, CString};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{BufWriter, Write};
use std::os::raw::c_int;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

use crate::ffi::{localtime_r, Tm};

/// Only two levels: Debug (diagnostic detail) / Info (normal runtime info).
/// Errors/warnings all go through log_info! (content preserved, no separate tiers).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(usize)]
pub enum LogLevel {
    Debug = 0,
    Info = 1,
}

impl LogLevel {
    fn as_str(&self) -> &'static str {
        match self {
            LogLevel::Debug => "DEBUG",
            LogLevel::Info => "INFO ",
        }
    }
}

pub struct LogConfig {
    pub level: LogLevel,
    pub file_path: String, // empty = default rolling path
}

static LOG_TX: OnceLock<Sender<String>> = OnceLock::new();
static LOG_LEVEL: AtomicUsize = AtomicUsize::new(LogLevel::Info as usize);
/// The active log file path resolved at init, for features like "export logs".
static ACTIVE_LOG_PATH: OnceLock<Option<std::path::PathBuf>> = OnceLock::new();

/// The active log file's absolute path (None = no file output this session; in practice
/// only observable before init).
pub fn active_log_path() -> Option<std::path::PathBuf> {
    ACTIVE_LOG_PATH.get().cloned().flatten()
}

// Bounded channel capacity: ~100KB worst case, far larger than a single summon's burst;
// logs are dropped only when disk writes stall severely.
const LOG_CHANNEL_CAPACITY: usize = 512;
const LOG_MAX_BYTES: u64 = 10 * 1024 * 1024;
const LOG_BACKUP_COUNT: usize = 5;

/// Diagnostic detail (per-event / enumeration / sorting), emitted only at the Debug tier.
#[macro_export]
macro_rules! log_debug {
    ($($arg:tt)*) => {
        $crate::logger::_log($crate::logger::LogLevel::Debug, format_args!($($arg)*))
    };
}

/// Normal runtime info (startup / toggles / menu / error notices), emitted at both tiers.
#[macro_export]
macro_rules! log_info {
    ($($arg:tt)*) => {
        $crate::logger::_log($crate::logger::LogLevel::Info, format_args!($($arg)*))
    };
}

/// Whether the diagnostic tier is on, so a caller can skip building a message it would only
/// throw away (the macro's `format_args!` is lazy, but expression arguments are evaluated first).
pub fn debug_enabled() -> bool {
    LOG_LEVEL.load(Ordering::Relaxed) == LogLevel::Debug as usize
}

/// Core function called by macros: threshold filter + timestamp + send to channel.
pub fn _log(level: LogLevel, args: fmt::Arguments<'_>) {
    let threshold =
        unsafe { std::mem::transmute::<usize, LogLevel>(LOG_LEVEL.load(Ordering::Relaxed)) };
    if level < threshold {
        return;
    }
    if let Some(tx) = LOG_TX.get() {
        let ts = now_timestamp();
        let msg = format!("{} {} {}\n", ts, level.as_str(), args);
        // Bounded channel: drop the newest entry when full; never block the caller
        // (logging must not stall the UI / event loop).
        let _ = tx.try_send(msg);
    }
}

/// Call early on the main thread to start the background writer thread.
pub fn init(config: &LogConfig, is_dev: bool) {
    let (tx, rx) = flume::bounded::<String>(LOG_CHANNEL_CAPACITY);
    LOG_TX.set(tx).ok();
    LOG_LEVEL.store(config.level as usize, Ordering::Relaxed);

    let file_path = resolve_file_path(config);
    ACTIVE_LOG_PATH
        .set(file_path.as_ref().map(|dest| dest.path.clone()))
        .ok();
    // Gathered on this thread, before the writer starts: the values are Foundation/sysctl reads
    // and the header they belong to is written by the writer thread, which has no business
    // touching Foundation on its own.
    let header = SessionHeader::new(collect_system_context());
    std::thread::Builder::new()
        .name("log-writer".into())
        .spawn(move || {
            crate::performance::set_current_thread_qos(crate::performance::ThreadQos::Background);
            writer_loop(rx, is_dev, file_path, header);
        })
        .expect("spawn log-writer thread");
    // Redirect stderr into the log pipeline: system output like NSLog/AppKit warnings
    // (e.g. Menu_Tracking internals) and panics go through stderr; without capture they
    // are invisible in our log (only the terminal / unified log sees them).
    capture_stderr();
}

/// Runtime log level adjustment (triggered by reload_config).
pub fn reconfigure(level: LogLevel) {
    LOG_LEVEL.store(level as usize, Ordering::Relaxed);
}

fn writer_loop(
    rx: Receiver<String>,
    is_dev: bool,
    file_path: Option<LogDestination>,
    header: SessionHeader,
) {
    let mut file =
        file_path.and_then(|destination| RollingLogFile::open(destination, header.clone()));

    // The launch's session header. It is written here, and again by `RollingLogFile` whenever that
    // writer creates a file (rotation, recreation after deletion), so every file the process appends
    // to says whose machine produced the records below it.
    let startup = header.block(HeaderReason::SessionStart);
    if is_dev {
        print!("{}", startup);
    }
    write_to_file(&mut file, &startup, Some(HeaderReason::SessionStart));

    while let Ok(msg) = rx.recv() {
        if is_dev {
            print!("{}", msg); // msg already contains \n
        }
        write_to_file(&mut file, &msg, None);
    }
}

/// The machine and build context repeated at the head of every file the writer creates.
///
/// The log is exported off the machine when something goes wrong, and the records that explain a
/// failure (SkyLight probes, AX coverage gaps, the private thumbnail backend) only mean something
/// once the OS version is known. Repeating the header after every rotation is what keeps that
/// context inside an exported *active* file, which can begin mid-run.
#[derive(Clone, Debug)]
struct SessionHeader {
    /// The already-escaped `key=value` payload of the `[system]` record.
    system: String,
}

/// Why a header block is being written. The marker keeps a repeated header from reading as a
/// second launch, which is the one thing a reader must not conclude from it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HeaderReason {
    SessionStart,
    Rotation,
    Recreated,
}

impl HeaderReason {
    fn marker(self) -> &'static str {
        match self {
            Self::SessionStart => "session started",
            Self::Rotation => "log rotated; the session continues",
            Self::Recreated => "log file was recreated; the session continues",
        }
    }
}

impl SessionHeader {
    fn new(system: String) -> Self {
        Self { system }
    }

    /// The two-record header, stamped with one timestamp so the marker and the machine
    /// description cannot be attributed to different moments.
    fn block_at(&self, timestamp: &str, reason: HeaderReason) -> String {
        format!(
            "{timestamp} INFO  [logger] {}\n{timestamp} INFO  [system] {}\n",
            reason.marker(),
            self.system
        )
    }

    fn block(&self, reason: HeaderReason) -> String {
        self.block_at(&now_timestamp(), reason)
    }
}

/// The `[system]` record's fields: the machine facts that change how every other record in the
/// file should be read. Values use the launch record's escaping, so one record stays one line and a
/// value cannot forge a field; a value the platform would not answer is written as `-` rather than
/// omitted, so a reader can tell "unknown" from "this build does not log it".
fn system_context(
    os_version: Option<&str>,
    os_build: Option<&str>,
    model: Option<&str>,
    locale: Option<&str>,
) -> String {
    format!(
        "os={} os_build={} arch={} model={} locale={}",
        escape_field(os_version.unwrap_or("")),
        escape_field(os_build.unwrap_or("")),
        escape_field(std::env::consts::ARCH),
        escape_field(model.unwrap_or("")),
        escape_field(locale.unwrap_or("")),
    )
}

fn collect_system_context() -> String {
    system_context(
        crate::ffi::sysctl_string("kern.osproductversion").as_deref(),
        crate::ffi::sysctl_string("kern.osversion").as_deref(),
        crate::ffi::sysctl_string("hw.model").as_deref(),
        crate::ffi::current_locale_identifier().as_deref(),
    )
}

struct LogDestination {
    path: PathBuf,
    rolling: bool,
}

struct RollingLogFile {
    writer: BufWriter<std::fs::File>,
    path: PathBuf,
    rolling: bool,
    identity: FileIdentity,
    disabled: bool,
    /// Repeated at the head of every file this writer creates, so a rotated or recreated file is
    /// still readable on its own.
    header: SessionHeader,
}

/// The inode the writer owns. Comparing it with the path is what distinguishes "the file is
/// still there" from "a new file now has the same name"; bytes written to the old inode after a
/// replacement are invisible and, once rotation can no longer happen by path, unbounded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileIdentity {
    dev: u64,
    ino: u64,
}

impl FileIdentity {
    fn of(metadata: &fs::Metadata) -> Self {
        Self {
            dev: metadata.dev(),
            ino: metadata.ino(),
        }
    }
}

/// Write one line while the destination is still usable. A destination whose rotation can no
/// longer be trusted is dropped instead of growing without its size bound.
///
/// `header` names the header block when `msg` *is* one (`Some(SessionStart)`); a rotation the
/// record triggers then uses that reason for the new file's header instead of the rotation marker.
fn write_to_file(file: &mut Option<RollingLogFile>, msg: &str, header: Option<HeaderReason>) {
    let keep_writing = file.as_mut().is_some_and(|log| log.write_line(msg, header));
    if !keep_writing {
        *file = None;
    }
}

/// Records larger than the file's whole budget cannot be rotated into compliance, so they are
/// dropped and replaced by this bounded notice. The notice is deliberately small enough to fit in
/// an empty active file; losing one pathological record is better than letting it defeat rotation.
fn bounded_record(msg: &str) -> Cow<'_, str> {
    if msg.len() as u64 <= LOG_MAX_BYTES {
        Cow::Borrowed(msg)
    } else {
        Cow::Owned(dropped_record_notice(msg.len()))
    }
}

/// The replacement for a record that cannot be written whole: oversized for the file's budget, or
/// larger than what a freshly rotated file has left after its header.
fn dropped_record_notice(record_len: usize) -> String {
    format!(
        "{} INFO  [logger] dropped oversized log record ({} bytes)\n",
        now_timestamp(),
        record_len
    )
}

/// Fit `record` inside `available` bytes: keep it, replace it with the bounded notice, or give up
/// when even the notice cannot fit. `None` means no admissible record exists for that space.
///
/// The notice can be larger than what is left when another process appended to the fresh file
/// between its creation and the measurement; writing either form there would break the bound.
fn bounded_record_to(record: Cow<'_, str>, available: u64) -> Option<Cow<'_, str>> {
    if record.len() as u64 <= available {
        return Some(record);
    }
    let notice = dropped_record_notice(record.len());
    if notice.len() as u64 > available {
        return None;
    }
    Some(Cow::Owned(notice))
}

impl RollingLogFile {
    fn open(destination: LogDestination, header: SessionHeader) -> Option<Self> {
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&destination.path)
            .map_err(|e| {
                // fallback to stderr on writer thread failure
                eprintln!(
                    "[logger] cannot open log file {}: {}",
                    destination.path.display(),
                    e
                );
            })
            .ok()?;
        let metadata = file
            .metadata()
            .map_err(|error| {
                eprintln!(
                    "[logger] cannot inspect log file {}: {}",
                    destination.path.display(),
                    error
                );
            })
            .ok()?;
        Some(Self {
            writer: BufWriter::new(file),
            path: destination.path,
            rolling: destination.rolling,
            identity: FileIdentity::of(&metadata),
            disabled: false,
            header,
        })
    }

    /// Append the header block to the file this writer owns and flush it. Flushing here is what
    /// keeps the block ahead of the next record: the writer is buffered, so a header left in the
    /// buffer could otherwise reach disk after records it is meant to introduce.
    fn write_header(&mut self, reason: HeaderReason) -> std::io::Result<()> {
        let block = self.header.block(reason);
        self.writer.write_all(block.as_bytes())?;
        self.writer.flush()
    }

    /// Write one line. `header` is `Some` when `msg` is the header block itself, which is what
    /// lets a rotation triggered by that block open the new file with the launch marker rather
    /// than the rotation marker. `false` means the file is no longer a safe destination: its
    /// identity, size or rotation state cannot be verified, so continuing to append could remove
    /// the size bound. The caller drops the destination when this returns `false`.
    fn write_line(&mut self, msg: &str, header: Option<HeaderReason>) -> bool {
        if self.disabled {
            return false;
        }
        if self.rolling {
            if let Err(error) = self.sync_current_file(header) {
                self.disable(&format!(
                    "cannot synchronize log file {}: {}",
                    self.path.display(),
                    error
                ));
                return false;
            }
        }
        let mut record = if self.rolling {
            bounded_record(msg)
        } else {
            Cow::Borrowed(msg)
        };
        let record_len = record.len() as u64;
        if self.rolling {
            let Some(current_len) = self.measure_len() else {
                return false;
            };
            if current_len.saturating_add(record_len) > LOG_MAX_BYTES {
                if let Err(error) = self.rotate(header.unwrap_or(HeaderReason::Rotation)) {
                    self.disable(&format!(
                        "cannot rotate log file {}: {}",
                        self.path.display(),
                        error
                    ));
                    return false;
                }
                if header.is_some() {
                    // The new file already opens with exactly this header, written by the
                    // rotation itself. Writing the record too would leave the file claiming a
                    // fresh launch continues an earlier session (rotation marker first).
                    return true;
                }
                // A rotation opens the new file with a header, which spends part of that file's
                // budget before the triggering record is written. Replacing a record that no
                // longer fits with the bounded notice is what keeps the size bound true.
                let Some(current_len) = self.measure_len() else {
                    return false;
                };
                let available = LOG_MAX_BYTES.saturating_sub(current_len);
                match bounded_record_to(record, available) {
                    Some(bounded) => record = bounded,
                    // Neither the record nor the notice fits inside the bound. Dropping the
                    // record is the only outcome that keeps the file within its budget.
                    None => return true,
                }
            }
        }
        let written = self
            .writer
            .write_all(record.as_bytes())
            .and_then(|()| self.writer.flush());
        // A failed write/flush may already have put an unknown prefix on disk. Retrying the same
        // record can duplicate that prefix, while retrying only the remainder cannot be derived
        // from the error; failing closed is the only response that preserves both the size bound
        // and the log stream's record boundaries.
        if let Err(error) = written {
            self.disable(&format!(
                "cannot write log file {}: {}",
                self.path.display(),
                error
            ));
            return false;
        }
        true
    }

    /// Keep the descriptor attached to the file the path currently names. Both a missing path and
    /// a same-name replacement are recoverable: reopen the path and continue there. Any error is
    /// left to the caller, which disables file output rather than writing into an inode the user
    /// can no longer open.
    fn sync_current_file(&mut self, pending_header: Option<HeaderReason>) -> std::io::Result<()> {
        match fs::metadata(&self.path) {
            Ok(metadata) => {
                if FileIdentity::of(&metadata) != self.identity {
                    self.reopen_current_path(pending_header)?;
                    eprintln!(
                        "[logger] log file {} was replaced; reopened the current file",
                        self.path.display()
                    );
                }
                Ok(())
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.reopen_current_path(pending_header)?;
                eprintln!(
                    "[logger] log file {} was missing; reopened it",
                    self.path.display()
                );
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    /// Reopen the active path after it was deleted or replaced underneath the process. The old
    /// descriptor is closed when the writer is replaced; preserving future records in the file the
    /// path names now is the only bounded recovery. A path that did not exist is a new file, so it
    /// gets the header every created file gets; a same-name replacement that already has content is
    /// someone else's stream and is left alone.
    ///
    /// `pending_header` is `Some` when the record about to be written *is* the header block (the
    /// launch's). The reopened file then gets no `Recreated` header: the pending block follows
    /// immediately and would otherwise leave the file saying "session continues" and then "session
    /// started".
    fn reopen_current_path(&mut self, pending_header: Option<HeaderReason>) -> std::io::Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        let was_empty = file.metadata()?.len() == 0;
        self.install_file(file)?;
        if was_empty && pending_header.is_none() {
            self.write_header(HeaderReason::Recreated)?;
        }
        Ok(())
    }

    fn install_file(&mut self, file: std::fs::File) -> std::io::Result<()> {
        let metadata = file.metadata()?;
        let identity = FileIdentity::of(&metadata);
        self.writer = BufWriter::new(file);
        self.identity = identity;
        Ok(())
    }

    /// The length of the descriptor this writer owns. The write path flushes every accepted line,
    /// and a failed flush disables the file, so at this boundary there is no buffered payload that
    /// the metadata would miss.
    fn current_len(&self) -> std::io::Result<u64> {
        Ok(self.writer.get_ref().metadata()?.len())
    }

    /// `current_len` for the write path: a file whose length cannot be read is no longer a safe
    /// destination, so this disables it and reports the failure the caller must propagate.
    fn measure_len(&mut self) -> Option<u64> {
        match self.current_len() {
            Ok(len) => Some(len),
            Err(error) => {
                self.disable(&format!(
                    "cannot measure log file {}: {}",
                    self.path.display(),
                    error
                ));
                None
            }
        }
    }

    /// Stop file output and leave the reason outside the log pipeline. `eprintln` is recaptured
    /// into that same pipeline after startup, so the independent copy goes to macOS unified
    /// logging through `syslog`: it does not depend on the log directory staying writable.
    fn disable(&mut self, reason: &str) {
        let one_line_reason = reason.replace(['\n', '\r'], " ");
        let notice = format!(
            "file logging disabled for {}: {}",
            self.path.display(),
            one_line_reason
        );
        eprintln!("[logger] {notice}");
        emit_independent_log(&notice);
        self.disabled = true;
    }

    /// Rotate into a fresh active file whose header says `reason`: a mid-session overflow says the
    /// session continues, while a header block that did not fit keeps saying the session started.
    fn rotate(&mut self, reason: HeaderReason) -> std::io::Result<()> {
        self.writer.flush()?;

        // Assemble the new active file, header included, under a fresh staging name. A reader --
        // the "export logs" snapshot included -- sees either no active file (the rotation gap) or
        // the finished one, never a file whose header has not been written yet. `create_new` is
        // what makes "fresh" true: an existing name, a staging file left by a crash or a symlink
        // planted at it, is never adopted, followed or truncated.
        let (mut staged, staging) = create_staging_file(&self.path)?;
        let block = self.header.block(reason);
        if let Err(error) = staged
            .write_all(block.as_bytes())
            .and_then(|()| staged.flush())
        {
            let _ = fs::remove_file(&staging);
            return Err(error);
        }

        // Find out whether this volume can publish by hard link BEFORE the old file is moved.
        // A capability failure discovered afterwards would strand the only exportable copy in .1
        // while the active path is gone; stopping here keeps the old log readable and only stops
        // new records. This covers the capability case only: a later I/O error during the publish
        // can still leave the old log in .1.
        if !hard_links_supported(&staging, &self.path) {
            let _ = fs::remove_file(&staging);
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "the log volume cannot publish the rotated file atomically",
            ));
        }

        if let Err(error) = self.shift_backups() {
            let _ = fs::remove_file(&staging);
            return Err(error);
        }

        match publish_exclusive(&staging, &self.path) {
            // The descriptor names the published inode; keeping it avoids reopening a path another
            // process could have replaced in the meantime.
            Ok(()) => self.install_file(staged),
            Err(error) => {
                let _ = fs::remove_file(&staging);
                Err(error)
            }
        }
    }

    /// Move the old active file into the numbered backups. Runs only after the volume has been
    /// shown to publish by hard link, which rules out the capability failure that would otherwise
    /// strand the old file; an I/O error during the publish that follows can still leave the old
    /// log only in `.1`.
    fn shift_backups(&self) -> std::io::Result<()> {
        let oldest = backup_path(&self.path, LOG_BACKUP_COUNT);
        if oldest.exists() {
            fs::remove_file(oldest)?;
        }
        for index in (1..LOG_BACKUP_COUNT).rev() {
            let source = backup_path(&self.path, index);
            if source.exists() {
                fs::rename(source, backup_path(&self.path, index + 1))?;
            }
        }
        fs::rename(&self.path, backup_path(&self.path, 1))
    }
}

/// How many staging names one rotation may try. The startup cleanup accepts only this range when
/// recognizing a generated name, so a user's similarly named file is never mistaken for one.
const STAGING_ATTEMPTS: u32 = 16;
/// How many probe names the hard-link support measurement may try.
const PROBE_ATTEMPTS: u32 = 4;

/// Create a fresh staging file next to the active path.
///
/// The name carries the process id and an attempt number, and `create_new` refuses every existing
/// path -- a leftover from a crashed rotation or a symlink someone placed there. A collision costs
/// one attempt rather than a truncation of whatever the name points at; after a few attempts the
/// rotation fails closed instead of adopting a file this writer does not own.
fn create_staging_file(active: &Path) -> std::io::Result<(std::fs::File, PathBuf)> {
    for attempt in 0..STAGING_ATTEMPTS {
        let staging = staging_path(active, attempt);
        match OpenOptions::new()
            .create_new(true)
            .append(true)
            .open(&staging)
        {
            Ok(file) => return Ok((file, staging)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "no free staging name for the rotated log file",
    ))
}

/// The staging names of one active path. Same directory, so the publish stays within one
/// filesystem; unique per rotation, so a crash leftover is never reused. The `.staged` suffix is
/// part of the generated shape: a user's date-like name under the same prefix does not match it.
fn staging_path(path: &Path, attempt: u32) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(format!(".tmp.{}.{}.staged", std::process::id(), attempt));
    PathBuf::from(value)
}

/// The name a hard-link support probe uses. Kept under the staging prefix so the startup cleanup
/// reaps one left by a crash.
fn probe_path(path: &Path, attempt: u32) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(format!(".tmp.{}.{}.probe", std::process::id(), attempt));
    PathBuf::from(value)
}

/// Whether this volume can create a hard link for the staged file, measured by doing it: a probe
/// name is linked to the staged inode and removed again. No errno classification is involved --
/// platforms disagree about which kind a missing link capability maps to -- and a probe name that
/// already exists only costs another attempt.
fn hard_links_supported(staging: &Path, path: &Path) -> bool {
    for attempt in 0..PROBE_ATTEMPTS {
        let probe = probe_path(path, attempt);
        match fs::hard_link(staging, &probe) {
            Ok(()) => {
                let _ = fs::remove_file(&probe);
                return true;
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return false,
        }
    }
    false
}

/// Publish `staging` under `path` only while that name is still free.
///
/// `hard_link` is the atomic no-replace publish on filesystems that support hard links: it creates
/// the active name only while it is free and fails with EEXIST otherwise, so a competing writer
/// that recreated the active path during the rotation gap is refused rather than overwritten --
/// the same fail-closed outcome the old `create_new` guard gave. The staged file is complete before
/// this call, so the name never points at a file whose header is missing. The staged name then
/// carries a second link to the same inode; it is removed, and a failed removal only leaves an
/// inert extra name (unique staging names are never reopened) for the age cleanup.
fn publish_exclusive(staging: &Path, path: &Path) -> std::io::Result<()> {
    fs::hard_link(staging, path)?;
    let _ = fs::remove_file(staging);
    Ok(())
}

/// Whether a file name is one this logger creates while rotating: `<active>.tmp.<pid>.<attempt>`,
/// optionally with the probe suffix. Parsed rather than prefix-matched, so a file a user keeps
/// under a similar name (for example `oh-my-tab.log.tmp.manual`) is never deleted by the age
/// cleanup.
fn is_staging_name(name: &str) -> bool {
    let Some(rest) = name.strip_prefix("oh-my-tab.log.tmp.") else {
        return false;
    };
    let (rest, max_attempts) = if let Some(rest) = rest.strip_suffix(".staged") {
        (rest, STAGING_ATTEMPTS)
    } else if let Some(rest) = rest.strip_suffix(".probe") {
        (rest, PROBE_ATTEMPTS)
    } else {
        return false;
    };
    let mut fields = rest.split('.');
    let (Some(pid), Some(attempt), None) = (fields.next(), fields.next(), fields.next()) else {
        return false;
    };
    if parse_generated_number(pid).is_none() {
        return false;
    }
    let Some(attempt) = parse_generated_number(attempt) else {
        return false;
    };
    attempt < max_attempts
}

/// A number exactly as the generator writes it: ASCII digits, no sign, no leading zeros. The
/// canonical form is what separates a generated name from a user's date-like name such as
/// `oh-my-tab.log.tmp.20261213.083000`.
fn parse_generated_number(text: &str) -> Option<u32> {
    if text.is_empty() || text.len() > 10 || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    if text.len() > 1 && text.starts_with('0') {
        return None;
    }
    text.parse::<u32>().ok()
}

fn backup_path(path: &Path, index: usize) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(format!(".{index}"));
    PathBuf::from(value)
}

extern "C" {
    fn pipe(fds: *mut c_int) -> c_int;
    fn syslog(priority: c_int, fmt: *const c_char, ...);
    fn dup2(oldfd: c_int, newfd: c_int) -> c_int;
    fn read(fd: c_int, buf: *mut std::ffi::c_void, count: usize) -> isize;
    fn close(fd: c_int) -> c_int;
}

/// Unified-logging emergency exit for the one message the file pipeline cannot carry: why file
/// logging stopped. The text is bounded because unified logging itself caps dynamic content, and
/// NUL/control newlines are removed so one reason remains one record.
fn emit_independent_log(message: &str) {
    const LOG_USER: c_int = 1 << 3;
    const LOG_ERR: c_int = 3;
    const SYSLOG_FORMAT: &[u8] = b"%s\0";
    const MAX_MESSAGE_BYTES: usize = 900;

    let mut message = message.replace(['\n', '\r', '\0'], " ");
    if message.len() > MAX_MESSAGE_BYTES {
        let mut end = MAX_MESSAGE_BYTES;
        while !message.is_char_boundary(end) {
            end -= 1;
        }
        message.truncate(end);
        message.push_str("...");
    }
    let Ok(message) = CString::new(message) else {
        return;
    };
    unsafe {
        syslog(
            LOG_USER | LOG_ERR,
            SYSLOG_FORMAT.as_ptr() as *const c_char,
            message.as_ptr(),
        );
    }
}

/// Redirect the process's stderr (fd 2) to a pipe; a reader thread hands each line to
/// the log pipeline at Info level. NSLog's visible output, AppKit internal warnings and
/// Rust panics all write to stderr; after redirection they appear in the normal log
/// format (timestamp + INFO) with a `[stderr]` prefix, instead of only in the terminal.
/// In dev mode the writer loop still prints to stdout, so the terminal keeps showing them.
fn capture_stderr() {
    unsafe {
        let mut fds: [c_int; 2] = [0; 2];
        if pipe(fds.as_mut_ptr()) != 0 {
            return;
        }
        let read_fd = fds[0];
        let write_fd = fds[1];
        if dup2(write_fd, 2) < 0 {
            let _ = close(read_fd);
            let _ = close(write_fd);
            return;
        }
        let _ = close(write_fd);
        std::thread::Builder::new()
            .name("stderr-reader".into())
            .spawn(move || {
                crate::performance::set_current_thread_qos(
                    crate::performance::ThreadQos::Background,
                );
                stderr_reader(read_fd);
            })
            .expect("spawn stderr-reader thread");
    }
}

/// Reader thread: blocks on the pipe, splits lines on \n (buffering partial lines),
/// strips trailing \r, and emits each line at Info level. If the pipe fills, this
/// thread blocks in read while the writer thread keeps draining; memory stays bounded.
fn stderr_reader(fd: c_int) {
    let mut buf = vec![0u8; 4096];
    let mut pending: Vec<u8> = Vec::new();
    unsafe {
        loop {
            let n = read(fd, buf.as_mut_ptr() as *mut std::ffi::c_void, buf.len());
            if n <= 0 {
                break;
            }
            let mut start = 0usize;
            for i in 0..n as usize {
                if buf[i] == b'\n' {
                    pending.extend_from_slice(&buf[start..i]);
                    let line = std::mem::take(&mut pending);
                    emit_stderr_line(&line);
                    start = i + 1;
                }
            }
            pending.extend_from_slice(&buf[start..n as usize]);
        }
    }
    // EOF (unreachable before process exit in practice): flush any trailing partial line.
    if !pending.is_empty() {
        emit_stderr_line(&pending);
    }
    unsafe {
        let _ = close(fd);
    }
}

fn emit_stderr_line(line: &[u8]) {
    // NSLog lines can end with \r (legacy line ending); strip only the \r.
    let trimmed = if line.last() == Some(&b'\r') {
        &line[..line.len() - 1]
    } else {
        line
    };
    let s = String::from_utf8_lossy(trimmed).into_owned();
    _log(LogLevel::Info, format_args!("[stderr] {}", s));
}

fn resolve_file_path(config: &LogConfig) -> Option<LogDestination> {
    // Dev mode also writes to a file: writer_loop prints to stdout AND the file when is_dev,
    // so dev logs persist (not lost when the terminal closes). The 30-day cleanup applies
    // to dev logs too.
    // User-supplied path: use verbatim (append mode, no rotation, no cleanup - the user
    // manages rotation themselves). We never write extra files into, or delete files from,
    // a user-specified location.
    if !config.file_path.is_empty() {
        return Some(LogDestination {
            path: PathBuf::from(&config.file_path),
            rolling: false,
        });
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".to_string());
    let dir = format!("{}/Library/Logs/oh-my-tab", home);
    let _ = std::fs::create_dir_all(&dir);
    // Prune logs older than 30 days at startup (default dir and app-owned logs only); never delete the active file.
    cleanup_old_logs(Path::new(&dir));
    Some(LogDestination {
        path: Path::new(&dir).join("oh-my-tab.log"),
        rolling: true,
    })
}

/// Delete app-owned log files and rolling backups in the log dir whose mtime is older than 30 days.
/// Judged by mtime only; the current file's mtime keeps updating as we write, so it's never pruned.
/// Only the default log dir is touched - never the directory of a user-supplied path.
fn cleanup_old_logs(dir: &Path) {
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    let cutoff = match SystemTime::now().checked_sub(Duration::from_secs(30 * 86_400)) {
        Some(c) => c,
        None => return,
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        // Keep the active rolling file; prune backups, a rotation staging file left by a crash,
        // and legacy per-launch logs by age.
        let is_backup = name
            .strip_prefix("oh-my-tab.log.")
            .is_some_and(|suffix| suffix.parse::<usize>().is_ok());
        let is_legacy = name.starts_with("oh-my-tab-") && name.ends_with(".log");
        let is_staging = is_staging_name(&name);
        if name == "oh-my-tab.log" || (!is_backup && !is_legacy && !is_staging) {
            continue;
        }
        // The link's own metadata, never the target's: a symlink placed at a log name must not
        // borrow the mtime of whatever it points at.
        if let Ok(meta) = fs::symlink_metadata(entry.path()) {
            if let Ok(mtime) = meta.modified() {
                if mtime < cutoff {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
    }
}

// Tm and localtime_r live in ffi.rs now

/// Seconds east of UTC -> the ISO-8601 offset: `Z` at zero, `+HH:MM` / `-HH:MM` otherwise. Pure.
/// The minutes are part of it because real offsets are not whole hours (India +05:30, Nepal +05:45,
/// Chatham +12:45, Newfoundland -03:30); the zone *name* is deliberately not used, because an
/// abbreviation such as CST is ambiguous. Every zone in current tzdata is a whole number of minutes
/// from UTC, so a sub-minute value — historical LMT data only — would be truncated, not rounded.
fn format_gmtoff(seconds: i64) -> String {
    if seconds == 0 {
        return "Z".to_string();
    }
    let sign = if seconds < 0 { '-' } else { '+' };
    let magnitude = seconds.abs();
    format!(
        "{}{:02}:{:02}",
        sign,
        magnitude / 3600,
        (magnitude % 3600) / 60
    )
}

/// Zero-dep ISO-8601 timestamp with milliseconds: the local wall clock plus its UTC offset. Local time
/// is what someone reading their own log expects to see; the offset is what puts two lines on one
/// timeline when they come from different zones, or when a DST fall-back hour appears twice inside a
/// single file.
fn now_timestamp() -> String {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs();
    let ms = now.subsec_millis();
    unsafe {
        let mut tm: Tm = std::mem::zeroed();
        let s = secs as i64;
        localtime_r(&s, &mut tm);
        format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}{}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec,
            ms,
            format_gmtoff(tm.tm_gmtoff),
        )
    }
}

/// The line a development script reads to prove which process and which build is running.
///
/// It is emitted once, early, on the calling thread, and carries the three facts a launch check
/// cannot get from the bundle on disk: the pid that answered, the executable that pid runs, and the
/// `CFBundleVersion` that executable's own bundle reports. A line is not a readiness signal — it
/// says who started, never that initialization finished.
pub(crate) fn launch_identity_line(
    pid: u32,
    executable: &str,
    bundle_version: &str,
    bundle_identifier: &str,
) -> String {
    // Every value is escaped for a single line: a path may contain a newline, and a value that broke
    // the line would let a reader attribute the fields of one record to another.
    format!(
        "[launch] pid={} executable={} version={} bundle={}",
        pid,
        escape_field(executable),
        escape_field(bundle_version),
        escape_field(bundle_identifier)
    )
}

/// Replace the characters that would let a value escape its field, so one record stays one line
/// and every field can be split out unambiguously.
fn escape_field(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            ' ' => escaped.push_str("\\s"),
            '=' => escaped.push_str("\\e"),
            '[' => escaped.push_str("\\o"),
            ']' => escaped.push_str("\\c"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            _ => escaped.push(ch),
        }
    }
    if escaped.is_empty() {
        return "-".to_string();
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_header() -> SessionHeader {
        SessionHeader::new("os=test os_build=test arch=test model=test locale=test".to_string())
    }

    fn open_test_log(destination: LogDestination) -> RollingLogFile {
        RollingLogFile::open(destination, test_header()).unwrap()
    }

    /// Every file whose name could be a staging file for this writer.
    fn staging_files(dir: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with("oh-my-tab.log.tmp."))
            })
            .collect()
    }

    #[test]
    fn the_system_record_orders_its_fields_and_marks_a_missing_value() {
        assert_eq!(
            system_context(
                Some("26.1"),
                Some("25B78"),
                Some("Mac16,12"),
                Some("zh-Hans_CN")
            ),
            format!(
                "os=26.1 os_build=25B78 arch={} model=Mac16,12 locale=zh-Hans_CN",
                std::env::consts::ARCH
            )
        );
        // A platform value that could not be read is a marker, not a shorter record: a reader has
        // to be able to tell "unknown" from "this build does not log the field at all".
        assert_eq!(
            system_context(None, None, None, None),
            format!(
                "os=- os_build=- arch={} model=- locale=-",
                std::env::consts::ARCH
            )
        );
    }

    #[test]
    fn a_system_value_cannot_forge_a_field_or_a_second_record() {
        let line = system_context(Some("26.1\n[launch] pid=9"), None, None, None);
        assert!(!line.contains('\n'), "{line}");
        assert!(!line.contains("[launch]"), "{line}");
        assert!(line.starts_with("os=26.1\\n\\olaunch\\c"), "{line}");
    }

    #[test]
    fn the_header_block_names_why_it_was_written_and_keeps_one_timestamp() {
        let header = test_header();
        let payload = "os=test os_build=test arch=test model=test locale=test";
        assert_eq!(
            header.block_at("STAMP", HeaderReason::SessionStart),
            format!("STAMP INFO  [logger] session started\nSTAMP INFO  [system] {payload}\n")
        );
        assert_eq!(
            header.block_at("STAMP", HeaderReason::Rotation),
            format!(
                "STAMP INFO  [logger] log rotated; the session continues\nSTAMP INFO  [system] {payload}\n"
            )
        );
        assert_eq!(
            header.block_at("STAMP", HeaderReason::Recreated),
            format!(
                "STAMP INFO  [logger] log file was recreated; the session continues\nSTAMP INFO  [system] {payload}\n"
            )
        );
    }

    #[test]
    fn the_launch_identity_line_carries_every_field_on_one_line() {
        let line = launch_identity_line(
            4242,
            "/Applications/Oh-My-Tab-Dev.app/Contents/MacOS/oh-my-tab",
            "20261017103000",
            "com.eacryo.oh-my-tab.dev",
        );
        let expected = concat!(
            "[launch] pid=4242 ",
            "executable=/Applications/Oh-My-Tab-Dev.app/Contents/MacOS/oh-my-tab ",
            "version=20261017103000 bundle=com.eacryo.oh-my-tab.dev"
        );
        assert_eq!(line, expected);
        assert!(!line.contains('\n'), "a record must stay one line");
    }

    #[test]
    fn a_hostile_value_cannot_forge_a_second_record_or_a_new_field() {
        // The counterexample this escapes for: a path containing a newline and a "version=" string
        // would otherwise let the last record win, which is exactly a wrong build reported as right.
        let line = launch_identity_line(1, "/tmp/a\n[launch] pid=999 version=evil", "1", "b");
        assert!(!line.contains('\n'), "{line}");
        assert_eq!(line.matches("[launch]").count(), 1, "{line}");
        assert_eq!(line.matches(" version=").count(), 1, "{line}");
        assert!(line.contains("version=1"), "{line}");
        assert!(line.contains("evil"), "the value is kept, escaped: {line}");
    }

    #[test]
    fn an_empty_field_is_a_marker_rather_than_a_missing_key() {
        let line = launch_identity_line(7, "", "", "");
        assert_eq!(line, "[launch] pid=7 executable=- version=- bundle=-");
    }

    #[test]
    fn the_field_codec_is_the_one_the_script_decodes() {
        // scripts/dev-restart.sh decodes with the inverse of this table; the two must stay
        // inverse or a path containing a space silently stops matching the built binary. Each
        // entry is the escape the script must undo, so the test states the contract the script
        // consumes instead of only the one the encoder produces.
        let cases = [
            ("a b", "a\\sb"),
            ("a\\b", "a\\\\b"),
            ("a=b", "a\\eb"),
            ("a[b]c", "a\\ob\\cc"),
            ("a\nb", "a\\nb"),
            ("a\rb", "a\\rb"),
            ("", "-"),
        ];
        for (plain, encoded) in cases {
            assert_eq!(escape_field(plain), encoded, "encoding {plain:?}");
        }
    }

    #[test]
    fn levels_map_to_padded_labels() {
        assert_eq!(LogLevel::Debug.as_str(), "DEBUG");
        assert_eq!(LogLevel::Info.as_str(), "INFO ");
        assert!(LogLevel::Debug < LogLevel::Info);
    }

    #[test]
    fn timestamps_are_well_formed() {
        // "YYYY-MM-DDTHH:MM:SS.mmm" plus the offset, which is "Z" in a UTC zone and six characters
        // elsewhere. The shape is asserted rather than a length: pinning the length is what a machine
        // in another zone would fail.
        let ts = now_timestamp();
        assert!(ts.len() >= 24, "{ts}");
        let (stamp, offset) = ts.split_at(23);
        let shape: Vec<char> = "0000-00-00T00:00:00.000".chars().collect();
        for (index, (got, want)) in stamp.chars().zip(shape).enumerate() {
            assert!(
                (want == '0' && got.is_ascii_digit()) || got == want,
                "position {index} of {ts}"
            );
        }
        if offset == "Z" {
            return;
        }
        assert_eq!(offset.len(), 6, "{ts}");
        assert!(offset.starts_with(['+', '-']), "{ts}");
        assert_eq!(offset.as_bytes()[3], b':', "{ts}");
    }

    #[test]
    fn gmtoff_covers_whole_and_fractional_hour_zones() {
        // Real offsets, the odd ones included: formatting hours alone passes the common cases and
        // silently drops the minutes of these.
        assert_eq!(format_gmtoff(0), "Z");
        assert_eq!(format_gmtoff(8 * 3600), "+08:00");
        assert_eq!(format_gmtoff(-8 * 3600), "-08:00");
        assert_eq!(format_gmtoff(5 * 3600 + 30 * 60), "+05:30"); // India
        assert_eq!(format_gmtoff(5 * 3600 + 45 * 60), "+05:45"); // Nepal
        assert_eq!(format_gmtoff(12 * 3600 + 45 * 60), "+12:45"); // Chatham Islands
        assert_eq!(format_gmtoff(-(3 * 3600 + 30 * 60)), "-03:30"); // Newfoundland
        assert_eq!(format_gmtoff(-(9 * 3600 + 30 * 60)), "-09:30"); // Marquesas
    }

    #[test]
    fn cleanup_old_logs_only_touches_stale_own_logs() {
        let dir = tempfile::tempdir().unwrap();
        let old = SystemTime::now()
            .checked_sub(Duration::from_secs(31 * 86_400))
            .unwrap();
        let fresh = SystemTime::now();
        let make = |name: &str, mtime: SystemTime| {
            let p = dir.path().join(name);
            std::fs::write(&p, "x").unwrap();
            let f = std::fs::File::open(&p).unwrap();
            f.set_modified(mtime).unwrap();
            p
        };
        // stale own log: removed.
        let stale = make("oh-my-tab-2020-01-01_00-00-00.log", old);
        // fresh own log: kept.
        let fresh_log = make("oh-my-tab-2099-01-01_00-00-00.log", fresh);
        // stale rotation staging file left by a crash: removed.
        let stale_staging = make("oh-my-tab.log.tmp.4242.0.staged", old);
        // a user's own file under a similar name: kept, because only the generated shape matches.
        let lookalike = make("oh-my-tab.log.tmp.manual", old);
        let date_like = make("oh-my-tab.log.tmp.20261213.083000", old);
        // stale but unrelated: skipped during cleanup.
        let foreign = make("something-else.log", old);
        cleanup_old_logs(dir.path());
        assert!(!stale.exists());
        assert!(!stale_staging.exists());
        assert!(lookalike.exists());
        assert!(date_like.exists());
        assert!(fresh_log.exists());
        assert!(foreign.exists());
    }

    #[test]
    fn rolling_log_rotates_and_keeps_numbered_backups() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oh-my-tab.log");
        std::fs::write(&path, "active").unwrap();
        std::fs::write(backup_path(&path, 1), "older").unwrap();

        let destination = LogDestination {
            path: path.clone(),
            rolling: true,
        };
        let mut log = open_test_log(destination);
        log.rotate(HeaderReason::Rotation).unwrap();

        assert_eq!(
            std::fs::read_to_string(backup_path(&path, 1)).unwrap(),
            "active"
        );
        assert_eq!(
            std::fs::read_to_string(backup_path(&path, 2)).unwrap(),
            "older"
        );
        assert!(
            staging_files(dir.path()).is_empty(),
            "no staging file may survive the publish"
        );
        // The new active file opens with the session header, not with the record that happened to
        // make the old file overflow: an exported snapshot starts here and has to be readable.
        let active = std::fs::read_to_string(&path).unwrap();
        let mut lines = active.lines();
        assert!(
            lines
                .next()
                .unwrap()
                .contains("[logger] log rotated; the session continues"),
            "{active}"
        );
        assert!(
            lines.next().unwrap().contains("[system] os=test"),
            "{active}"
        );
        assert_eq!(lines.next(), None, "{active}");
    }

    #[test]
    fn rolling_log_rotates_before_writing_past_size_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oh-my-tab.log");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(LOG_MAX_BYTES).unwrap();

        let destination = LogDestination {
            path: path.clone(),
            rolling: true,
        };
        let mut log = open_test_log(destination);
        log.write_line("next message\n", None);

        assert_eq!(
            std::fs::metadata(backup_path(&path, 1)).unwrap().len(),
            LOG_MAX_BYTES
        );
        let active = std::fs::read_to_string(&path).unwrap();
        // The header is written first; the record that triggered the rotation follows it.
        assert!(
            active.contains("[logger] log rotated; the session continues"),
            "{active}"
        );
        assert!(
            active.find("[system]").unwrap() < active.find("next message").unwrap(),
            "{active}"
        );
        assert!(active.ends_with("next message\n"), "{active}");
    }

    #[test]
    fn rolling_log_reopens_after_its_directory_is_deleted() {
        let root = tempfile::tempdir().unwrap();
        let log_dir = root.path().join("logs");
        std::fs::create_dir(&log_dir).unwrap();
        let path = log_dir.join("oh-my-tab.log");
        std::fs::write(&path, "active").unwrap();

        let destination = LogDestination {
            path: path.clone(),
            rolling: true,
        };
        let mut log = open_test_log(destination);
        std::fs::remove_file(&path).unwrap();
        std::fs::remove_dir(&log_dir).unwrap();

        assert!(log.write_line("after delete\n", None));

        let active = std::fs::read_to_string(&path).unwrap();
        // A recreated file is a new file and carries the header for the same reason a rotated one
        // does; its records otherwise have no machine context anywhere in the file.
        assert!(
            active.contains("[logger] log file was recreated; the session continues"),
            "{active}"
        );
        assert!(active.ends_with("after delete\n"), "{active}");
    }

    #[test]
    fn rolling_log_disables_instead_of_appending_when_rotation_cannot_complete() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oh-my-tab.log");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(LOG_MAX_BYTES).unwrap();
        drop(file);
        // A directory at the oldest backup's path cannot be removed as a file. The exact errno
        // is platform-specific; what matters is that it is not "the active file was deleted",
        // so reopening it would merely repeat the same failure forever.
        std::fs::create_dir(backup_path(&path, LOG_BACKUP_COUNT)).unwrap();

        let destination = LogDestination {
            path: path.clone(),
            rolling: true,
        };
        let mut log = open_test_log(destination);

        assert!(!log.write_line("next message\n", None));
        assert!(!log.write_line("must not append\n", None));
        assert_eq!(std::fs::metadata(&path).unwrap().len(), LOG_MAX_BYTES);
    }

    #[test]
    fn rolling_log_follows_a_same_name_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oh-my-tab.log");
        std::fs::write(&path, "original\n").unwrap();

        let destination = LogDestination {
            path: path.clone(),
            rolling: true,
        };
        let mut log = open_test_log(destination);
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, "replacement\n").unwrap();

        assert!(log.write_line("after replacement\n", None));

        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "replacement\nafter replacement\n"
        );
    }

    #[test]
    fn rolling_log_drops_an_oversized_record_on_an_empty_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oh-my-tab.log");
        let destination = LogDestination {
            path: path.clone(),
            rolling: true,
        };
        let mut log = open_test_log(destination);
        let oversized = "x".repeat(LOG_MAX_BYTES as usize + 1);

        assert!(log.write_line(&oversized, None));

        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.len() < LOG_MAX_BYTES as usize);
        assert!(written.contains("dropped oversized log record"));
    }

    #[test]
    fn rolling_log_drops_an_oversized_record_after_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oh-my-tab.log");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(LOG_MAX_BYTES).unwrap();
        drop(file);
        let destination = LogDestination {
            path: path.clone(),
            rolling: true,
        };
        let mut log = open_test_log(destination);
        let oversized = "x".repeat(LOG_MAX_BYTES as usize + 1);

        assert!(log.write_line(&oversized, None));

        assert_eq!(
            std::fs::metadata(backup_path(&path, 1)).unwrap().len(),
            LOG_MAX_BYTES
        );
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.len() < LOG_MAX_BYTES as usize);
        assert!(written.contains("dropped oversized log record"));
    }

    #[test]
    fn a_record_that_only_fits_before_rotation_is_replaced_by_the_notice() {
        // The rotation header spends part of the new file's budget. A record that would fit in an
        // empty file but not after the header must not push the file past LOG_MAX_BYTES, and it
        // must not be written to the old file either, which is already full.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oh-my-tab.log");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(LOG_MAX_BYTES).unwrap();
        drop(file);
        let destination = LogDestination {
            path: path.clone(),
            rolling: true,
        };
        let mut log = open_test_log(destination);
        let almost_a_full_file = "x".repeat(LOG_MAX_BYTES as usize - 50);

        assert!(log.write_line(&almost_a_full_file, None));

        assert_eq!(
            std::fs::metadata(backup_path(&path, 1)).unwrap().len(),
            LOG_MAX_BYTES
        );
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(
            written.contains("dropped oversized log record"),
            "{written}"
        );
        assert!(!written.contains('x'), "{written}");
        assert!(written.len() < LOG_MAX_BYTES as usize);
    }

    #[test]
    fn a_launch_header_that_does_not_fit_rotates_into_one_session_header() {
        // The old file has less room left than the launch header needs, so the header itself
        // triggers the rotation. The new file must say the session started: the rotation marker
        // there would describe a brand-new launch as a continuation of the previous session.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oh-my-tab.log");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(LOG_MAX_BYTES - 4).unwrap();
        drop(file);
        let destination = LogDestination {
            path: path.clone(),
            rolling: true,
        };
        let mut log = open_test_log(destination);
        let startup = test_header().block(HeaderReason::SessionStart);

        assert!(log.write_line(&startup, Some(HeaderReason::SessionStart)));

        assert_eq!(
            std::fs::metadata(backup_path(&path, 1)).unwrap().len(),
            LOG_MAX_BYTES - 4
        );
        let active = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = active.lines().collect();
        assert_eq!(lines.len(), 2, "{active}");
        assert!(
            lines[0].contains("[logger] session started"),
            "a launch must not be recorded as a rotated continuation: {active}"
        );
        assert!(lines[1].contains("[system] os=test"), "{active}");
        assert!(!active.contains("log rotated"), "{active}");
    }

    #[test]
    fn a_launch_header_written_into_a_recreated_file_is_the_only_header() {
        // The path disappears between open() and the first write. The reopen must not add a
        // "session continues" header: the pending launch header follows immediately and has to be
        // the file's head, or the file describes a new launch as a continuation first.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oh-my-tab.log");
        std::fs::write(&path, "active").unwrap();
        let destination = LogDestination {
            path: path.clone(),
            rolling: true,
        };
        let mut log = open_test_log(destination);
        std::fs::remove_file(&path).unwrap();
        let startup = test_header().block(HeaderReason::SessionStart);

        assert!(log.write_line(&startup, Some(HeaderReason::SessionStart)));

        let active = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = active.lines().collect();
        assert_eq!(lines.len(), 2, "{active}");
        assert!(lines[0].contains("[logger] session started"), "{active}");
        assert!(lines[1].contains("[system] os=test"), "{active}");
        assert!(!active.contains("was recreated"), "{active}");
    }

    #[test]
    fn a_record_is_kept_replaced_or_dropped_by_the_space_it_has() {
        let kept = bounded_record_to(Cow::Borrowed("short\n"), 100).unwrap();
        assert_eq!(kept.as_ref(), "short\n");

        let long = "x".repeat(200);
        let replaced = bounded_record_to(Cow::Borrowed(long.as_str()), 120).unwrap();
        assert!(
            replaced.contains("dropped oversized log record (200 bytes)"),
            "{replaced}"
        );

        // Not even the notice fits: writing either form would break the size bound.
        assert!(bounded_record_to(Cow::Borrowed("x"), 0).is_none());
    }

    #[test]
    fn only_the_generated_staging_shape_is_recognized() {
        assert!(is_staging_name("oh-my-tab.log.tmp.4242.0.staged"));
        assert!(is_staging_name("oh-my-tab.log.tmp.4242.15.staged"));
        assert!(is_staging_name("oh-my-tab.log.tmp.4242.0.probe"));
        assert!(!is_staging_name("oh-my-tab.log.tmp"));
        assert!(!is_staging_name("oh-my-tab.log.tmp.manual"));
        assert!(!is_staging_name("oh-my-tab.log.tmp.4242.0"));
        assert!(!is_staging_name("oh-my-tab.log.tmp.1"));
        assert!(!is_staging_name("oh-my-tab.log.tmp.1.2.3"));
        assert!(!is_staging_name("oh-my-tab.log.tmp.-1.2"));
        assert!(!is_staging_name("oh-my-tab.log.1"));
        // Date-and-time-like names, and attempt numbers outside the generator's ranges, are not
        // generated names and must survive the cleanup.
        assert!(!is_staging_name("oh-my-tab.log.tmp.20261213.083000"));
        assert!(!is_staging_name("oh-my-tab.log.tmp.4242.16.staged"));
        assert!(!is_staging_name("oh-my-tab.log.tmp.4242.03.staged"));
        assert!(!is_staging_name("oh-my-tab.log.tmp.04242.0.staged"));
        assert!(!is_staging_name("oh-my-tab.log.tmp.4242.4.probe"));
    }

    #[test]
    fn a_rotation_that_cannot_probe_stops_before_touching_the_old_log() {
        // Every probe name is taken, so the capability measurement fails. The rotation must stop
        // before moving anything: the old active log and every backup stay byte-identical, and
        // only the staging file it created is cleaned up.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oh-my-tab.log");
        std::fs::write(&path, "active log").unwrap();
        std::fs::write(backup_path(&path, 1), "older backup").unwrap();
        for attempt in 0..PROBE_ATTEMPTS {
            std::fs::write(probe_path(&path, attempt), "taken").unwrap();
        }

        let destination = LogDestination {
            path: path.clone(),
            rolling: true,
        };
        let mut log = open_test_log(destination);
        let error = log.rotate(HeaderReason::Rotation).unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "active log");
        assert_eq!(
            std::fs::read_to_string(backup_path(&path, 1)).unwrap(),
            "older backup"
        );
        assert!(!backup_path(&path, 2).exists());
        let leftovers = staging_files(dir.path());
        assert_eq!(leftovers.len(), PROBE_ATTEMPTS as usize, "{leftovers:?}");
        assert!(
            leftovers
                .iter()
                .all(|path| path.to_string_lossy().ends_with(".probe")),
            "only the probe files the test created may remain: {leftovers:?}"
        );
    }

    #[test]
    fn the_hard_link_probe_measures_by_linking_and_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oh-my-tab.log");
        let staging = staging_path(&path, 0);
        std::fs::write(&staging, "header").unwrap();

        assert!(hard_links_supported(&staging, &path));
        assert!(!probe_path(&path, 0).exists(), "the probe name is removed");
        assert!(staging.exists(), "the staged file is not consumed");
        assert_eq!(
            std::fs::read_to_string(&staging).unwrap(),
            "header",
            "the probe leaves the staged content alone"
        );
    }

    #[test]
    fn the_hard_link_probe_reports_an_unusable_volume_and_skips_taken_names() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oh-my-tab.log");
        let staging = staging_path(&path, 0);
        std::fs::write(&staging, "header").unwrap();

        // A taken probe name is not evidence about the volume: the probe moves on to the next one.
        std::fs::write(probe_path(&path, 0), "not ours").unwrap();
        assert!(hard_links_supported(&staging, &path));

        // A source that cannot be linked is the failure the probe is there to catch.
        assert!(!hard_links_supported(
            &dir.path().join("missing-staging"),
            &path
        ));
    }

    #[test]
    fn publishing_a_staged_file_never_overwrites_a_same_name_file() {
        let dir = tempfile::tempdir().unwrap();
        let staging = staging_path(&dir.path().join("oh-my-tab.log"), 0);
        let path = dir.path().join("oh-my-tab.log");
        std::fs::write(&staging, "staged header").unwrap();
        std::fs::write(&path, "someone else's file").unwrap();

        let error = publish_exclusive(&staging, &path).unwrap_err();

        // A competing writer that recreated the active path during the rotation gap is refused,
        // not overwritten; the caller removes the staged file and disables file logging.
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "someone else's file"
        );
        assert_eq!(std::fs::read_to_string(&staging).unwrap(), "staged header");
    }

    #[test]
    fn publishing_a_staged_file_exposes_the_finished_file_under_the_active_name() {
        let dir = tempfile::tempdir().unwrap();
        let staging = staging_path(&dir.path().join("oh-my-tab.log"), 0);
        let path = dir.path().join("oh-my-tab.log");
        std::fs::write(&staging, "staged header").unwrap();

        publish_exclusive(&staging, &path).unwrap();

        assert_eq!(std::fs::read_to_string(&path).unwrap(), "staged header");
        assert!(!staging.exists());
    }

    #[test]
    fn a_planted_staging_symlink_is_neither_followed_nor_published() {
        // The first staging name is a symlink to a file with content. `create_new` refuses the
        // existing name, so the rotation moves to the next one; the link's target keeps its bytes
        // and the active file that appears is a regular file with a header, not the link.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oh-my-tab.log");
        std::fs::write(&path, "active").unwrap();
        let victim = dir.path().join("victim.txt");
        std::fs::write(&victim, "precious bytes").unwrap();
        let planted = staging_path(&path, 0);
        std::os::unix::fs::symlink(&victim, &planted).unwrap();

        let destination = LogDestination {
            path: path.clone(),
            rolling: true,
        };
        let mut log = open_test_log(destination);
        log.rotate(HeaderReason::Rotation).unwrap();

        assert_eq!(
            std::fs::read_to_string(&victim).unwrap(),
            "precious bytes",
            "a planted link's target must never be truncated"
        );
        assert!(
            std::fs::symlink_metadata(&planted)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the planted link is left alone, not adopted"
        );
        assert!(
            std::fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_file(),
            "the active file must be a regular file"
        );
        let active = std::fs::read_to_string(&path).unwrap();
        assert!(
            active.contains("[logger] log rotated; the session continues"),
            "{active}"
        );
        assert_eq!(
            staging_files(dir.path()).len(),
            1,
            "only the planted link may remain staged"
        );
    }

    #[test]
    fn a_non_rolling_custom_file_keeps_an_oversized_record_whole() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("custom.log");
        let destination = LogDestination {
            path: path.clone(),
            rolling: false,
        };
        let mut log = open_test_log(destination);
        let oversized = "x".repeat(LOG_MAX_BYTES as usize + 1);

        assert!(log.write_line(&oversized, None));

        assert_eq!(std::fs::metadata(&path).unwrap().len(), LOG_MAX_BYTES + 1);
    }
}
