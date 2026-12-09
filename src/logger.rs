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
    std::thread::Builder::new()
        .name("log-writer".into())
        .spawn(move || {
            crate::performance::set_current_thread_qos(crate::performance::ThreadQos::Background);
            writer_loop(rx, is_dev, file_path);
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

fn writer_loop(rx: Receiver<String>, is_dev: bool, file_path: Option<LogDestination>) {
    let mut file = file_path.and_then(RollingLogFile::open);

    // Write a session boundary marker on every launch so a stable log file still separates runs.
    let startup = format!("{} INFO  [logger] session started\n", now_timestamp());
    if is_dev {
        print!("{}", startup);
    }
    write_to_file(&mut file, &startup);

    while let Ok(msg) = rx.recv() {
        if is_dev {
            print!("{}", msg); // msg already contains \n
        }
        write_to_file(&mut file, &msg);
    }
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
fn write_to_file(file: &mut Option<RollingLogFile>, msg: &str) {
    let keep_writing = file.as_mut().is_some_and(|log| log.write_line(msg));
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
        Cow::Owned(format!(
            "{} INFO  [logger] dropped oversized log record ({} bytes)\n",
            now_timestamp(),
            msg.len()
        ))
    }
}

impl RollingLogFile {
    fn open(destination: LogDestination) -> Option<Self> {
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
        })
    }

    /// Write one line. `false` means the file is no longer a safe destination: its identity,
    /// size or rotation state cannot be verified, so continuing to append could remove the size
    /// bound. The caller drops the destination when this returns `false`.
    fn write_line(&mut self, msg: &str) -> bool {
        if self.disabled {
            return false;
        }
        if self.rolling {
            if let Err(error) = self.sync_current_file() {
                self.disable(&format!(
                    "cannot synchronize log file {}: {}",
                    self.path.display(),
                    error
                ));
                return false;
            }
        }
        let record = if self.rolling {
            bounded_record(msg)
        } else {
            Cow::Borrowed(msg)
        };
        let record_len = record.len() as u64;
        if self.rolling {
            let current_len = match self.current_len() {
                Ok(len) => len,
                Err(error) => {
                    self.disable(&format!(
                        "cannot measure log file {}: {}",
                        self.path.display(),
                        error
                    ));
                    return false;
                }
            };
            if current_len.saturating_add(record_len) > LOG_MAX_BYTES {
                if let Err(error) = self.rotate() {
                    self.disable(&format!(
                        "cannot rotate log file {}: {}",
                        self.path.display(),
                        error
                    ));
                    return false;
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
    fn sync_current_file(&mut self) -> std::io::Result<()> {
        match fs::metadata(&self.path) {
            Ok(metadata) => {
                if FileIdentity::of(&metadata) != self.identity {
                    self.reopen_current_path()?;
                    eprintln!(
                        "[logger] log file {} was replaced; reopened the current file",
                        self.path.display()
                    );
                }
                Ok(())
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.reopen_current_path()?;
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
    /// path names now is the only bounded recovery.
    fn reopen_current_path(&mut self) -> std::io::Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        self.install_file(file)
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

    fn rotate(&mut self) -> std::io::Result<()> {
        self.writer.flush()?;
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
        fs::rename(&self.path, backup_path(&self.path, 1))?;
        // The rotation must produce an empty file. `create` would silently adopt a file another
        // writer managed to recreate in the rename/open gap; if that file was already full, this
        // writer would append past the budget it had just measured on the old inode. A same-name
        // winner makes the rotation fail closed instead.
        let file = create_rotated_active_file(&self.path)?;
        self.install_file(file)
    }
}

fn create_rotated_active_file(path: &Path) -> std::io::Result<std::fs::File> {
    OpenOptions::new().create_new(true).append(true).open(path)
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
        // Keep the active rolling file; prune backups and legacy per-launch logs by age.
        let is_backup = name
            .strip_prefix("oh-my-tab.log.")
            .is_some_and(|suffix| suffix.parse::<usize>().is_ok());
        let is_legacy = name.starts_with("oh-my-tab-") && name.ends_with(".log");
        if name == "oh-my-tab.log" || (!is_backup && !is_legacy) {
            continue;
        }
        if let Ok(meta) = entry.metadata() {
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
        // stale but unrelated: skipped during cleanup.
        let foreign = make("something-else.log", old);
        cleanup_old_logs(dir.path());
        assert!(!stale.exists());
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
        let mut log = RollingLogFile::open(destination).unwrap();
        log.rotate().unwrap();

        assert_eq!(
            std::fs::read_to_string(backup_path(&path, 1)).unwrap(),
            "active"
        );
        assert_eq!(
            std::fs::read_to_string(backup_path(&path, 2)).unwrap(),
            "older"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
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
        let mut log = RollingLogFile::open(destination).unwrap();
        log.write_line("next message\n");

        assert_eq!(
            std::fs::metadata(backup_path(&path, 1)).unwrap().len(),
            LOG_MAX_BYTES
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "next message\n");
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
        let mut log = RollingLogFile::open(destination).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::remove_dir(&log_dir).unwrap();

        assert!(log.write_line("after delete\n"));

        assert_eq!(std::fs::read_to_string(&path).unwrap(), "after delete\n");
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
        let mut log = RollingLogFile::open(destination).unwrap();

        assert!(!log.write_line("next message\n"));
        assert!(!log.write_line("must not append\n"));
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
        let mut log = RollingLogFile::open(destination).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, "replacement\n").unwrap();

        assert!(log.write_line("after replacement\n"));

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
        let mut log = RollingLogFile::open(destination).unwrap();
        let oversized = "x".repeat(LOG_MAX_BYTES as usize + 1);

        assert!(log.write_line(&oversized));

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
        let mut log = RollingLogFile::open(destination).unwrap();
        let oversized = "x".repeat(LOG_MAX_BYTES as usize + 1);

        assert!(log.write_line(&oversized));

        assert_eq!(
            std::fs::metadata(backup_path(&path, 1)).unwrap().len(),
            LOG_MAX_BYTES
        );
        let written = std::fs::read_to_string(&path).unwrap();
        assert!(written.len() < LOG_MAX_BYTES as usize);
        assert!(written.contains("dropped oversized log record"));
    }

    #[test]
    fn rotated_active_file_creation_refuses_an_existing_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oh-my-tab.log");
        std::fs::write(&path, "already here").unwrap();

        let error = create_rotated_active_file(&path).unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "already here");
    }

    #[test]
    fn a_non_rolling_custom_file_keeps_an_oversized_record_whole() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("custom.log");
        let destination = LogDestination {
            path: path.clone(),
            rolling: false,
        };
        let mut log = RollingLogFile::open(destination).unwrap();
        let oversized = "x".repeat(LOG_MAX_BYTES as usize + 1);

        assert!(log.write_line(&oversized));

        assert_eq!(std::fs::metadata(&path).unwrap().len(), LOG_MAX_BYTES + 1);
    }
}
