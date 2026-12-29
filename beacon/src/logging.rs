use std::collections::VecDeque;
use std::fmt::{self, Display, Write as FmtWrite};
use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::os::unix::io::{AsRawFd, FromRawFd};
use std::sync::{Arc, Mutex};

use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

pub const MAX_LOG_SIZE: u64 = 5 << 20; // 5 MiB
const DEFAULT_RING_CAP: usize = 300;
const ROLLOVER_NOTICE: &[u8] = b"(log started over: it reached its size limit)\n";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Debug = 0,
    Info = 1,
    Warn = 2,
    Error = 3,
}

impl Level {
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "debug" => Self::Debug,
            "warn" | "warning" => Self::Warn,
            "error" => Self::Error,
            _ => Self::Info,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Debug => "DEBUG",
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Text,
    Json,
}

pub struct LogRing {
    lines: Mutex<VecDeque<String>>,
    cap: usize,
}

impl LogRing {
    pub fn new(cap: usize) -> Self {
        let cap = cap.max(1);
        Self {
            lines: Mutex::new(VecDeque::with_capacity(cap.min(300))),
            cap,
        }
    }

    pub fn push(&self, line: String) {
        let mut buf = self.lines.lock().unwrap_or_else(|e| e.into_inner());
        if buf.len() == self.cap {
            buf.pop_front();
        }
        buf.push_back(line);
    }

    pub fn lines(&self) -> Vec<String> {
        self.lines
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect()
    }
}

pub struct CappedFile {
    file: File,
    max: u64,
}

impl CappedFile {
    /// Returns `Some(CappedFile)` only when `file` is a regular file starting near-empty (<=1 KiB).
    pub fn wrap_if_fresh(file: File, max: u64) -> Result<Self, File> {
        match file.metadata() {
            Ok(meta) if meta.is_file() && meta.len() <= 1024 => Ok(Self { file, max }),
            _ => Err(file),
        }
    }
}

impl Write for CappedFile {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if let Ok(meta) = self.file.metadata()
            && meta.len().saturating_add(buf.len() as u64) > self.max
            && self.file.set_len(0).is_ok()
        {
            let _ = self.file.seek(SeekFrom::Start(0));
            let _ = self.file.write_all(ROLLOVER_NOTICE);
        }
        self.file.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

enum Output {
    Capped(CappedFile),
    Raw(Box<dyn Write + Send>),
    #[cfg(test)]
    Discard,
}

impl Write for Output {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Capped(c) => c.write(buf),
            Self::Raw(w) => w.write(buf),
            #[cfg(test)]
            Self::Discard => Ok(buf.len()),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Capped(c) => c.flush(),
            Self::Raw(w) => w.flush(),
            #[cfg(test)]
            Self::Discard => Ok(()),
        }
    }
}

struct LoggerInner {
    level: Level,
    format: Format,
    ring: Arc<LogRing>,
    out: Mutex<Output>,
}

#[derive(Clone)]
pub struct Logger {
    inner: Arc<LoggerInner>,
}

impl fmt::Debug for Logger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Logger")
            .field("level", &self.inner.level)
            .finish()
    }
}

impl Logger {
    pub fn setup(level: &str, format: &str) -> (Self, Arc<LogRing>) {
        let lvl = Level::parse(level);
        let fmt = if format.trim().eq_ignore_ascii_case("json") {
            Format::Json
        } else {
            Format::Text
        };
        let out = dup_stderr_output();
        let ring = Arc::new(LogRing::new(DEFAULT_RING_CAP));
        let logger = Self {
            inner: Arc::new(LoggerInner {
                level: lvl,
                format: fmt,
                ring: ring.clone(),
                out: Mutex::new(out),
            }),
        };
        (logger, ring)
    }

    #[cfg(test)]
    pub fn discard() -> Self {
        Self::discard_with_ring(DEFAULT_RING_CAP).0
    }

    #[cfg(test)]
    pub fn discard_with_ring(cap: usize) -> (Self, Arc<LogRing>) {
        let ring = Arc::new(LogRing::new(cap));
        let logger = Self {
            inner: Arc::new(LoggerInner {
                level: Level::Debug,
                format: Format::Text,
                ring: ring.clone(),
                out: Mutex::new(Output::Discard),
            }),
        };
        (logger, ring)
    }

    pub fn debug(&self, msg: &str, kvs: &[(&str, &dyn Display)]) {
        self.log(Level::Debug, msg, kvs);
    }

    pub fn info(&self, msg: &str, kvs: &[(&str, &dyn Display)]) {
        self.log(Level::Info, msg, kvs);
    }

    pub fn warn(&self, msg: &str, kvs: &[(&str, &dyn Display)]) {
        self.log(Level::Warn, msg, kvs);
    }

    pub fn error(&self, msg: &str, kvs: &[(&str, &dyn Display)]) {
        self.log(Level::Error, msg, kvs);
    }

    pub fn log(&self, level: Level, msg: &str, kvs: &[(&str, &dyn Display)]) {
        if level < self.inner.level {
            return;
        }
        let ts = now_rfc3339();
        let mut ring_line = String::with_capacity(64 + msg.len() + kvs.len() * 16);
        let _ = write!(ring_line, "{ts} {} {msg}", level.as_str());
        for (k, v) in kvs {
            let _ = write!(ring_line, " {k}={v}");
        }
        self.inner.ring.push(ring_line.clone());

        let mut out_line = match self.inner.format {
            Format::Text => {
                ring_line.push('\n');
                ring_line
            }
            Format::Json => {
                let mut s = String::with_capacity(80 + msg.len() + kvs.len() * 20);
                s.push_str("{\"time\":\"");
                json_escape_into(&mut s, &ts);
                s.push_str("\",\"level\":\"");
                s.push_str(level.as_str());
                s.push_str("\",\"msg\":\"");
                json_escape_into(&mut s, msg);
                s.push('"');
                for (k, v) in kvs {
                    s.push_str(",\"");
                    json_escape_into(&mut s, k);
                    s.push_str("\":\"");
                    json_escape_into(&mut s, &v.to_string());
                    s.push('"');
                }
                s.push_str("}\n");
                s
            }
        };

        if let Ok(mut out) = self.inner.out.lock() {
            let _ = out.write_all(out_line.as_bytes());
        }
        out_line.clear();
    }
}

fn dup_stderr_output() -> Output {
    let stderr_fd = std::io::stderr().as_raw_fd();
    // Safety: dup() returns a new fd owned by File, so dropping it won't close real stderr.
    let dup_fd = unsafe { libc::dup(stderr_fd) };
    if dup_fd < 0 {
        return Output::Raw(Box::new(std::io::stderr()));
    }
    let file = unsafe { File::from_raw_fd(dup_fd) };
    match CappedFile::wrap_if_fresh(file, MAX_LOG_SIZE) {
        Ok(cf) => Output::Capped(cf),
        Err(f) => Output::Raw(Box::new(f)),
    }
}

fn now_rfc3339() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string())
}

fn json_escape_into(dst: &mut String, s: &str) {
    for c in s.chars() {
        match c {
            '"' => dst.push_str("\\\""),
            '\\' => dst.push_str("\\\\"),
            '\n' => dst.push_str("\\n"),
            '\r' => dst.push_str("\\r"),
            '\t' => dst.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(dst, "\\u{:04x}", c as u32);
            }
            c => dst.push(c),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, OpenOptions};

    #[test]
    fn capped_starts_over_at_limit() {
        let dir = std::env::temp_dir().join("beacon-log-cap-test");
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("beacon.log");
        let _ = fs::remove_file(&path);
        let f = File::create(&path).unwrap();
        let mut w = CappedFile::wrap_if_fresh(f, 200).unwrap();
        for _ in 0..50 {
            w.write_all(b"an old line\n").unwrap();
        }
        w.write_all(b"the newest line\n").unwrap();
        let got = fs::read_to_string(&path).unwrap();
        assert!(got.len() <= 200, "got {} bytes", got.len());
        assert!(got.starts_with("(log started over"));
        assert!(got.ends_with("the newest line\n"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn capped_leaves_older_output_alone() {
        let dir = std::env::temp_dir().join("beacon-log-old-test");
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("shared.log");
        let older = "someone else's line\n".repeat(100);
        fs::write(&path, &older).unwrap();
        let f = OpenOptions::new().append(true).open(&path).unwrap();
        match CappedFile::wrap_if_fresh(f, 200) {
            Ok(_) => panic!("should not cap non-empty file"),
            Err(mut raw) => raw.write_all(b"ours\n").unwrap(),
        }
        assert_eq!(fs::read_to_string(&path).unwrap(), format!("{older}ours\n"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ring_wrap_around_and_order() {
        let (log, ring) = Logger::discard_with_ring(3);
        for msg in ["one", "two", "three", "four", "five"] {
            log.info(msg, &[]);
        }
        let lines = ring.lines();
        assert_eq!(lines.len(), 3);
        assert!(lines[0].contains("three"));
        assert!(lines[1].contains("four"));
        assert!(lines[2].contains("five"));
    }

    #[test]
    fn ring_formats_kv_pairs() {
        let (log, ring) = Logger::discard_with_ring(10);
        log.info("ready", &[("comp", &"ssdp"), ("port", &1900)]);
        let lines = ring.lines();
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("comp=ssdp"));
        assert!(lines[0].contains("port=1900"));
    }
}
