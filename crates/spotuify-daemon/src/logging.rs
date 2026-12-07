use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use fs2::FileExt;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::EnvFilter;

const LOG_NAME: &str = "spotuify.log";
const LOCK_NAME: &str = ".spotuify-log.lock";
const DEFAULT_MAX_LOG_SIZE_MB: u32 = 10;
const DEFAULT_MAX_LOG_FILES: u32 = 7;
pub const MAX_RECORD_BYTES: usize = 64 * 1024;
const MAX_TAIL_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogFormat {
    Text,
    Json,
}

impl LogFormat {
    pub fn from_env_or_default() -> Self {
        match std::env::var("SPOTUIFY_LOG_FORMAT").ok().as_deref() {
            Some("json") | Some("jsonl") => Self::Json,
            _ => Self::Text,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LogBudget {
    pub max_file_bytes: u64,
    pub max_files: usize,
}

impl LogBudget {
    pub fn from_mb_and_files(max_size_mb: u32, max_files: u32) -> io::Result<Self> {
        let max_file_bytes = u64::from(max_size_mb) * 1024 * 1024;
        Self::from_bytes_and_files(max_file_bytes, max_files as usize)
    }

    pub fn from_bytes_and_files(max_file_bytes: u64, max_files: usize) -> io::Result<Self> {
        if max_file_bytes == 0
            || max_files == 0
            || max_file_bytes.checked_mul(max_files as u64).is_none()
        {
            return Err(io::Error::other(
                "log size cap and file count must be positive with a representable total byte cap",
            ));
        }
        Ok(Self {
            max_file_bytes,
            max_files,
        })
    }

    pub fn from_env_or_default() -> io::Result<Self> {
        let max_size_mb = std::env::var("SPOTUIFY_LOG_MAX_SIZE_MB")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(DEFAULT_MAX_LOG_SIZE_MB);
        let max_files = std::env::var("SPOTUIFY_LOG_MAX_FILES")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(DEFAULT_MAX_LOG_FILES);
        Self::from_mb_and_files(max_size_mb, max_files)
    }
}

fn regular_open(path: &Path, create: bool, append: bool) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true)
        .write(create || append)
        .create(create)
        .append(append)
        .truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let file = opts.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("log path must be a regular file"));
    }
    Ok(file)
}

fn lock_log_dir(dir: &Path) -> io::Result<File> {
    let file = regular_open(&dir.join(LOCK_NAME), true, false)?;
    file.lock_exclusive()?;
    Ok(file)
}

fn rotated_archives(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    if !dir.exists() {
        return Ok(files);
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|s| s.strip_prefix("spotuify."))
            .and_then(|s| s.strip_suffix(".log"))
        else {
            continue;
        };
        if id.len() == 20
            && id.bytes().all(|b| b.is_ascii_digit())
            && id.parse::<u64>().is_ok()
            && entry.file_type()?.is_file()
        {
            files.push(entry.path());
        }
    }
    files.sort();
    Ok(files)
}

fn legacy_daily_archives(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    if !dir.exists() {
        return Ok(files);
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(date_str) = name.to_str().and_then(|s| s.strip_prefix("spotuify.log.")) else {
            continue;
        };
        if chrono::NaiveDate::parse_from_str(date_str, "%Y-%m-%d").is_ok()
            && entry.file_type()?.is_file()
        {
            files.push(entry.path());
        }
    }
    files.sort();
    Ok(files)
}

pub fn total_log_bytes(dir: &Path) -> u64 {
    let size = |path: &Path| fs::metadata(path).map_or(0, |meta| meta.len());
    let archived: u64 = rotated_archives(dir)
        .unwrap_or_default()
        .iter()
        .map(|p| size(p))
        .sum();
    let legacy: u64 = legacy_daily_archives(dir)
        .unwrap_or_default()
        .iter()
        .map(|p| size(p))
        .sum();
    archived + legacy + size(&dir.join(LOG_NAME))
}

fn diagnostic_record(message: &str) -> Vec<u8> {
    let mut bytes = serde_json::json!({
        "timestamp": chrono::Utc::now().to_rfc3339(),
        "level": "WARN",
        "target": "spotuify::logging",
        "fields": { "message": message }
    })
    .to_string()
    .into_bytes();
    bytes.push(b'\n');
    bytes
}

#[derive(Clone)]
struct BoundedLogWriter {
    dir: PathBuf,
    budget: LogBudget,
}

impl BoundedLogWriter {
    fn new(dir: PathBuf, budget: LogBudget) -> io::Result<Self> {
        spotuify_protocol::paths::ensure_private_dir(&dir).map_err(io::Error::other)?;
        let writer = Self { dir, budget };
        writer.commit(&[], false, true)?;
        Ok(writer)
    }

    fn commit(&self, bytes: &[u8], oversized: bool, scan_archives: bool) -> io::Result<()> {
        let _lock = lock_log_dir(&self.dir)?;
        let omitted;
        let mut record = bytes;
        if oversized || bytes.len() as u64 > self.budget.max_file_bytes {
            omitted = diagnostic_record("log record omitted: exceeds bounded record/file size");
            record = &omitted;
        }
        let active = self.dir.join(LOG_NAME);
        let mut file = regular_open(&active, true, true)?;
        let len = file.metadata()?.len();
        let startup_notice;
        if len > self.budget.max_file_bytes && record.is_empty() {
            startup_notice =
                diagnostic_record("oversized existing log rotated to enforce configured cap");
            record = &startup_notice;
        }
        if record.len() as u64 > self.budget.max_file_bytes {
            return Err(io::Error::other("log diagnostic exceeds size cap"));
        }
        let mut rotated = false;
        if len > self.budget.max_file_bytes
            || len.saturating_add(record.len() as u64) > self.budget.max_file_bytes
        {
            let last = rotated_archives(&self.dir)?.last().and_then(|p| {
                p.file_name()?
                    .to_str()?
                    .strip_prefix("spotuify.")?
                    .strip_suffix(".log")?
                    .parse::<u64>()
                    .ok()
            });
            let next = match last {
                Some(last) => last
                    .checked_add(1)
                    .ok_or_else(|| io::Error::other("log archive sequence exhausted"))?,
                None => 0,
            };
            let archive = self.dir.join(format!("spotuify.{next:020}.log"));
            if archive.symlink_metadata().is_ok() {
                return Err(io::Error::other("archive path already exists"));
            }
            drop(file);
            fs::rename(&active, &archive)?;
            file = match regular_open(&active, true, true) {
                Ok(file) => file,
                Err(error) => {
                    if active.symlink_metadata().is_err() {
                        let _ = fs::rename(&archive, &active);
                    }
                    return Err(error);
                }
            };
            rotated = true;
        }
        if scan_archives || rotated {
            let _ = spotuify_protocol::paths::secure_private_file_if_exists(&active);
            let mut retained = legacy_daily_archives(&self.dir)?;
            retained.extend(rotated_archives(&self.dir)?);
            for path in &retained {
                let _ = spotuify_protocol::paths::secure_private_file_if_exists(path);
                if path.symlink_metadata()?.len() > self.budget.max_file_bytes {
                    fs::remove_file(path)?;
                }
            }
            retained.retain(|p| p.exists());
            let excess = retained.len().saturating_sub(self.budget.max_files - 1);
            for path in retained.into_iter().take(excess) {
                fs::remove_file(path)?;
            }
        }
        let start = file.metadata()?.len();
        if let Err(error) = file.write_all(record) {
            let _ = file.set_len(start);
            return Err(error);
        }
        Ok(())
    }
}

struct BoundedRecord<'a> {
    writer: &'a BoundedLogWriter,
    bytes: Vec<u8>,
    oversized: bool,
}

impl Write for BoundedRecord<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if !self.oversized && self.bytes.len().saturating_add(bytes.len()) <= MAX_RECORD_BYTES {
            self.bytes.extend_from_slice(bytes);
        } else {
            self.bytes.clear();
            self.oversized = true;
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for BoundedRecord<'_> {
    fn drop(&mut self) {
        if !self.bytes.is_empty() || self.oversized {
            let _ = self.writer.commit(&self.bytes, self.oversized, false);
        }
    }
}

impl<'a> MakeWriter<'a> for BoundedLogWriter {
    type Writer = BoundedRecord<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        BoundedRecord {
            writer: self,
            bytes: Vec::new(),
            oversized: false,
        }
    }
}

pub fn init() -> Result<WorkerGuard> {
    init_with_format(LogFormat::from_env_or_default())
}

pub fn init_with_format(format: LogFormat) -> Result<WorkerGuard> {
    let path = log_path()?;
    let dir = path
        .parent()
        .context("log path has no parent directory")?
        .to_path_buf();
    let budget = LogBudget::from_env_or_default().context("invalid log storage budget")?;
    let bounded = BoundedLogWriter::new(dir.clone(), budget)
        .with_context(|| format!("failed to init bounded log at {}", dir.display()))?;
    let (non_blocking, guard) = tracing_appender::non_blocking(BoundedIoAdapter(bounded));
    let writer = EventBufferingMakeWriter(non_blocking);
    let filter = resolve_log_filter();

    match format {
        LogFormat::Json => {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_writer(writer)
                .with_ansi(false)
                .json()
                .with_current_span(true)
                .with_span_list(false)
                .try_init();
        }
        LogFormat::Text => {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_writer(writer)
                .with_ansi(false)
                .try_init();
        }
    }

    Ok(guard)
}

struct BoundedIoAdapter(BoundedLogWriter);

impl Write for BoundedIoAdapter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let oversized = buf.len() > MAX_RECORD_BYTES;
        self.0.commit(buf, oversized, false)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct EventBufferingMakeWriter(tracing_appender::non_blocking::NonBlocking);

struct BufferedEventWriter<'a> {
    inner: &'a tracing_appender::non_blocking::NonBlocking,
    bytes: Vec<u8>,
    oversized: bool,
}

impl Write for BufferedEventWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if !self.oversized && self.bytes.len().saturating_add(buf.len()) <= MAX_RECORD_BYTES {
            self.bytes.extend_from_slice(buf);
        } else {
            self.bytes.clear();
            self.oversized = true;
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for BufferedEventWriter<'_> {
    fn drop(&mut self) {
        if self.oversized {
            let omitted = diagnostic_record("log record omitted: exceeds bounded record/file size");
            let mut sink = self.inner.clone();
            let _ = sink.write_all(&omitted);
        } else if !self.bytes.is_empty() {
            let mut sink = self.inner.clone();
            let _ = sink.write_all(&self.bytes);
        }
    }
}

impl<'a> MakeWriter<'a> for EventBufferingMakeWriter {
    type Writer = BufferedEventWriter<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        BufferedEventWriter {
            inner: &self.0,
            bytes: Vec::new(),
            oversized: false,
        }
    }
}

fn resolve_log_filter() -> EnvFilter {
    EnvFilter::try_from_env("SPOTUIFY_LOG")
        .or_else(|_| EnvFilter::try_from_env("RUST_LOG"))
        .unwrap_or_else(|_| {
            EnvFilter::new(
                "spotuify=debug,info,\
                 tantivy::directory::file_watcher=error,\
                 tantivy::directory::managed_directory=error",
            )
        })
}

pub fn log_path() -> Result<PathBuf> {
    Ok(spotuify_protocol::paths::log_dir().join(LOG_NAME))
}

pub fn active_log_path() -> Result<PathBuf> {
    let base = log_path()?;
    if base.is_file() {
        return Ok(base);
    }
    let Some(dir) = base.parent() else {
        return Ok(base);
    };
    newest_log_file(dir).map_or(Ok(base), Ok)
}

pub fn read_tail(lines: usize) -> Result<String> {
    if lines == 0 {
        return Ok(String::new());
    }
    read_tail_from_path(&active_log_path()?, lines)
}

fn read_tail_from_path(path: &Path, lines: usize) -> Result<String> {
    if lines == 0 {
        return Ok(String::new());
    }
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(String::new()),
        Err(error) => {
            return Err(error).with_context(|| format!("failed to open {}", path.display()));
        }
    };
    let length = file
        .metadata()
        .with_context(|| format!("failed to inspect {}", path.display()))?
        .len();
    let start = length.saturating_sub(MAX_TAIL_BYTES as u64);
    let boundary_start = start.saturating_sub(1);
    file.seek(SeekFrom::Start(boundary_start))
        .with_context(|| format!("failed to seek {}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(length - boundary_start)
        .read_to_end(&mut bytes)
        .with_context(|| format!("failed to read {}", path.display()))?;
    let payload = if start == 0 {
        bytes.as_slice()
    } else if bytes.first() == Some(&b'\n') {
        &bytes[1..]
    } else {
        bytes
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(&[][..], |newline| &bytes[newline + 1..])
    };
    let contents = std::str::from_utf8(payload)
        .with_context(|| format!("log tail in {} is not valid UTF-8", path.display()))?;
    let selected = contents.lines().rev().take(lines).collect::<Vec<_>>();
    if start > 0 && selected.len() < lines {
        anyhow::bail!(
            "requested {lines} log lines exceed the {MAX_TAIL_BYTES}-byte tail limit for {}; request fewer lines or inspect the file directly",
            path.display()
        );
    }
    Ok(selected.into_iter().rev().collect::<Vec<_>>().join("\n"))
}

fn newest_log_file(dir: &Path) -> Option<PathBuf> {
    let entries = fs::read_dir(dir).ok()?;
    let mut newest: Option<(std::time::SystemTime, PathBuf)> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !(name.starts_with("spotuify.log")
            || (name.starts_with("spotuify.") && name.ends_with(".log")))
        {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let modified = metadata.modified().unwrap_or(std::time::UNIX_EPOCH);
        match newest {
            Some((current, _)) if modified <= current => {}
            _ => newest = Some((modified, path)),
        }
    }
    newest.map(|(_, path)| path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn bounded_log_rotates_at_byte_cap_and_prunes_excess_files() {
        let temp = tempfile::tempdir().expect("tempdir");
        let budget = LogBudget::from_bytes_and_files(256, 3).expect("valid budget");
        let writer = BoundedLogWriter::new(temp.path().to_path_buf(), budget).expect("init");
        let record = b"{\"line\":1,\"msg\":\"bounded log test record\"}\n";
        for _ in 0..40 {
            writer.commit(record, false, false).expect("commit");
        }
        let archives = rotated_archives(temp.path()).expect("archives");
        assert!(archives.len() <= 2);
        assert!(total_log_bytes(temp.path()) <= 256 * 3);
        let active_len = fs::metadata(temp.path().join(LOG_NAME))
            .expect("active log")
            .len();
        assert!(active_len <= 256);
    }

    #[cfg(unix)]
    #[test]
    fn bounded_log_secures_permissions_and_prunes_legacy_daily_files() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().expect("tempdir");
        let dir = temp.path();
        for day in 1..=8 {
            let path = dir.join(format!("spotuify.log.2026-01-{day:02}"));
            fs::write(&path, b"existing").expect("write legacy");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("loosen");
        }
        let budget = LogBudget::from_bytes_and_files(1024, 3).expect("budget");
        let _writer = BoundedLogWriter::new(dir.to_path_buf(), budget).expect("init");
        let legacy = legacy_daily_archives(dir).expect("legacy");
        assert_eq!(legacy.len(), 2);
        for path in legacy {
            let mode = fs::metadata(&path).expect("meta").permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let active_mode = fs::metadata(dir.join(LOG_NAME))
            .expect("active meta")
            .permissions()
            .mode();
        assert_eq!(active_mode & 0o777, 0o600);
    }

    #[test]
    fn invalid_log_budget_is_rejected() {
        assert!(LogBudget::from_mb_and_files(0, 7).is_err());
        assert!(LogBudget::from_mb_and_files(10, 0).is_err());
        assert!(LogBudget::from_bytes_and_files(u64::MAX, 2).is_err());
    }

    #[test]
    fn read_tail_handles_missing_empty_and_zero_line_requests() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("spotuify.log");
        assert_eq!(read_tail_from_path(&path, 10).expect("missing file"), "");
        fs::write(&path, "").expect("write empty");
        assert_eq!(read_tail_from_path(&path, 10).expect("empty file"), "");
        fs::write(&path, "one\ntwo\n").expect("write lines");
        assert_eq!(read_tail_from_path(&path, 0).expect("zero lines"), "");
        assert_eq!(read_tail_from_path(&path, 1).expect("one line"), "two");
    }

    #[test]
    fn log_path_honors_spotuify_log_dir_env() {
        let _g = ENV_LOCK.lock().expect("env lock");
        let prev = std::env::var_os("SPOTUIFY_LOG_DIR");
        std::env::set_var("SPOTUIFY_LOG_DIR", "/tmp/spotuify-test-logs");
        let path = log_path().expect("log_path");
        assert_eq!(path, PathBuf::from("/tmp/spotuify-test-logs/spotuify.log"));
        if let Some(v) = prev {
            std::env::set_var("SPOTUIFY_LOG_DIR", v);
        } else {
            std::env::remove_var("SPOTUIFY_LOG_DIR");
        }
    }

    #[test]
    fn active_log_path_prefers_newest_rotated_file_when_base_absent() {
        let temp = tempfile::tempdir().expect("tempdir");
        let rotated = temp.path().join("spotuify.log.2026-05-21");
        fs::write(&rotated, "new").expect("write rotated");
        let active = newest_log_file(temp.path()).expect("active log");
        assert_eq!(active, rotated);
    }

    #[test]
    fn resolve_log_filter_prefers_spotuify_log_over_rust_log() {
        let _g = ENV_LOCK.lock().expect("env lock");
        let prev_s = std::env::var_os("SPOTUIFY_LOG");
        let prev_r = std::env::var_os("RUST_LOG");
        std::env::set_var("SPOTUIFY_LOG", "spotuify=trace");
        std::env::set_var("RUST_LOG", "debug");
        let filter = resolve_log_filter();
        assert!(filter.to_string().contains("spotuify"));
        restore("SPOTUIFY_LOG", prev_s);
        restore("RUST_LOG", prev_r);
    }

    fn restore(key: &str, prev: Option<std::ffi::OsString>) {
        if let Some(v) = prev {
            std::env::set_var(key, v);
        } else {
            std::env::remove_var(key);
        }
    }
}
