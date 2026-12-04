//! A tiny size-capped rotating file logger behind the `log` facade.
//!
//! * Default level `info`; `AGENT_SWARM_LOG=debug` or `[log] level` raise it.
//! * The file is opened lazily on the first record that passes the level
//!   filter, so short-lived processes (hooks) that log nothing never touch it.
//! * When the file exceeds `max_size_mb` it is rotated to `.1`, `.2`, ... and
//!   only `max_files` rotated files are kept, so disk use is bounded by
//!   `(max_files + 1) * max_size_mb`.
//! * Lines are appended with `O_APPEND` and a single `write`, so several
//!   processes can share the file.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use log::{LevelFilter, Log, Metadata, Record};

pub const ENV_LOG: &str = "AGENT_SWARM_LOG";

/// Parse a level name.
pub fn parse_level(s: &str) -> Option<LevelFilter> {
    match s.trim().to_ascii_lowercase().as_str() {
        "off" => Some(LevelFilter::Off),
        "error" => Some(LevelFilter::Error),
        "warn" | "warning" => Some(LevelFilter::Warn),
        "info" => Some(LevelFilter::Info),
        "debug" => Some(LevelFilter::Debug),
        "trace" => Some(LevelFilter::Trace),
        _ => None,
    }
}

struct State {
    file: Option<File>,
    size: u64,
}

pub struct FileLogger {
    path: PathBuf,
    level: LevelFilter,
    max_bytes: u64,
    max_files: u32,
    state: Mutex<State>,
}

impl FileLogger {
    pub fn new(path: PathBuf, level: LevelFilter, max_bytes: u64, max_files: u32) -> FileLogger {
        FileLogger {
            path,
            level,
            max_bytes: max_bytes.max(4096),
            max_files,
            state: Mutex::new(State {
                file: None,
                size: 0,
            }),
        }
    }

    fn open(&self) -> std::io::Result<(File, u64)> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        use std::os::unix::fs::OpenOptionsExt;
        let f = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&self.path)?;
        let size = f.metadata().map(|m| m.len()).unwrap_or(0);
        Ok((f, size))
    }

    fn write_line(&self, line: &str) {
        let Ok(mut st) = self.state.lock() else {
            return;
        };
        if st.file.is_none() {
            match self.open() {
                Ok((f, size)) => {
                    st.file = Some(f);
                    st.size = size;
                }
                Err(_) => return,
            }
        }
        if st.size + line.len() as u64 > self.max_bytes {
            st.file = None;
            // Another process may have rotated already; re-check the size.
            let current = std::fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
            if current + line.len() as u64 > self.max_bytes {
                rotate(&self.path, self.max_files);
            }
            match self.open() {
                Ok((f, size)) => {
                    st.file = Some(f);
                    st.size = size;
                }
                Err(_) => return,
            }
        }
        if let Some(f) = st.file.as_mut() {
            if f.write_all(line.as_bytes()).is_ok() {
                st.size += line.len() as u64;
            }
        }
    }
}

/// Shift `log` → `log.1` → `log.2` ..., dropping anything beyond `max_files`.
/// Only the rotated files that exist are touched (one directory read), so
/// a huge `max_files` costs nothing.
pub fn rotate(path: &Path, max_files: u32) {
    let name = |i: u32| -> PathBuf {
        let mut s = path.as_os_str().to_owned();
        s.push(format!(".{i}"));
        PathBuf::from(s)
    };
    if max_files == 0 {
        let _ = std::fs::remove_file(path);
        return;
    }
    let mut present = rotated_files(path);
    // Highest first: `i` moves to `i + 1`, which is already out of the way.
    present.sort_unstable_by(|a, b| b.cmp(a));
    for i in present {
        if i >= max_files {
            let _ = std::fs::remove_file(name(i));
        } else {
            let _ = std::fs::rename(name(i), name(i + 1));
        }
    }
    let _ = std::fs::rename(path, name(1));
}

/// The numbers `n >= 1` of the existing rotated files `<path>.<n>`.
fn rotated_files(path: &Path) -> Vec<u32> {
    let (Some(dir), Some(base)) = (path.parent(), path.file_name()) else {
        return Vec::new();
    };
    let mut prefix = base.to_os_string();
    prefix.push(".");
    let prefix = prefix.to_string_lossy().into_owned();
    let Ok(rd) = std::fs::read_dir(if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    }) else {
        return Vec::new();
    };
    rd.flatten()
        .filter_map(|e| {
            let n = e.file_name();
            let n = n.to_str()?;
            let i: u32 = n.strip_prefix(&prefix)?.parse().ok()?;
            (i >= 1 && n == format!("{prefix}{i}")).then_some(i)
        })
        .collect()
}

impl Log for FileLogger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.level() <= self.level
    }

    fn log(&self, record: &Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let ts = chrono::Local::now().format("%Y-%m-%dT%H:%M:%S%.3f%:z");
        let message = record.args().to_string();
        let line = format!(
            "{ts} {:<5} [{}] {}: {}\n",
            record.level(),
            std::process::id(),
            one_line(record.target()),
            one_line(&message)
        );
        self.write_line(&line);
    }

    fn flush(&self) {
        if let Ok(mut st) = self.state.lock() {
            if let Some(f) = st.file.as_mut() {
                let _ = f.flush();
            }
        }
    }
}

/// `s` as one line of the log: line breaks and every other control
/// character (and the Unicode line and paragraph separators) written out
/// (`\n`, `\u{1b}`), so that text from elsewhere (another machine's error
/// output) can neither add lines nor send escape sequences to a terminal
/// that shows the log.
fn one_line(s: &str) -> std::borrow::Cow<'_, str> {
    let escape = |c: char| c.is_control() || c == '\u{2028}' || c == '\u{2029}';
    if !s.chars().any(escape) {
        return std::borrow::Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        if escape(c) {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    std::borrow::Cow::Owned(out)
}

/// Install the global logger. Safe to call more than once (later calls are
/// ignored).
pub fn init(path: PathBuf, level: LevelFilter, max_size_mb: u64, max_files: u32) {
    let logger = FileLogger::new(
        path,
        level,
        max_size_mb.saturating_mul(1024 * 1024),
        max_files,
    );
    if log::set_boxed_logger(Box::new(logger)).is_ok() {
        log::set_max_level(level);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels() {
        assert_eq!(parse_level("INFO"), Some(LevelFilter::Info));
        assert_eq!(parse_level("debug"), Some(LevelFilter::Debug));
        assert_eq!(parse_level("warning"), Some(LevelFilter::Warn));
        assert_eq!(parse_level("loud"), None);
    }

    #[test]
    fn rotation_caps_size() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.log");
        let lg = FileLogger::new(p.clone(), LevelFilter::Info, 4096, 2);
        let line = format!("{}\n", "y".repeat(99));
        for _ in 0..500 {
            lg.write_line(&line);
        }
        let main = std::fs::metadata(&p).unwrap().len();
        assert!(main <= 4096, "main log {main} bytes");
        assert!(dir.path().join("x.log.1").exists());
        assert!(dir.path().join("x.log.2").exists());
        assert!(!dir.path().join("x.log.3").exists());
    }

    /// Only existing rotated files are shifted (gaps kept, extras dropped),
    /// so a huge `max_files` is as cheap as a small one.
    #[test]
    fn rotation_touches_only_existing_files() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.log");
        let f = |n: &str| dir.path().join(n);
        for (name, body) in [
            ("a.log", "cur"),
            ("a.log.1", "one"),
            ("a.log.3", "three"),
            ("a.log.01", "not ours"),
            ("a.log.x", "not ours"),
        ] {
            std::fs::write(f(name), body).unwrap();
        }
        let t = std::time::Instant::now();
        rotate(&p, u32::MAX);
        assert!(t.elapsed() < std::time::Duration::from_secs(1));
        let read = |n: &str| std::fs::read_to_string(f(n)).ok();
        assert_eq!(read("a.log"), None);
        assert_eq!(read("a.log.1").as_deref(), Some("cur"));
        assert_eq!(read("a.log.2").as_deref(), Some("one"));
        assert_eq!(read("a.log.4").as_deref(), Some("three"));
        assert_eq!(read("a.log.01").as_deref(), Some("not ours"));
        assert_eq!(read("a.log.x").as_deref(), Some("not ours"));
        // max_files = 2: everything from .2 on is dropped
        std::fs::write(&p, "new").unwrap();
        rotate(&p, 2);
        assert_eq!(read("a.log.1").as_deref(), Some("new"));
        assert_eq!(read("a.log.2").as_deref(), Some("cur"));
        assert_eq!(read("a.log.3"), None);
        assert_eq!(read("a.log.4"), None);
        assert_eq!(read("a.log.5"), None);
    }

    /// H12: text from another machine cannot add lines to the log: a
    /// record is one line, its control characters written out.
    #[test]
    fn a_record_is_one_line_without_control_characters() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("one.log");
        let lg = FileLogger::new(p.clone(), LevelFilter::Info, 1 << 20, 1);
        let remote = "a\nb\u{1b}[2J\r\tc\u{85}d\u{2028}e";
        lg.log(
            &Record::builder()
                .level(log::Level::Warn)
                .target("t")
                .args(format_args!("ssh failed: {remote}"))
                .build(),
        );
        let text = std::fs::read_to_string(&p).unwrap();
        assert_eq!(text.matches('\n').count(), 1, "{text:?}");
        assert!(text.ends_with('\n'));
        let body = &text[..text.len() - 1];
        assert!(
            !body
                .chars()
                .any(|c| c.is_control() || c == '\u{2028}' || c == '\u{2029}'),
            "{text:?}"
        );
        assert!(
            body.ends_with("ssh failed: a\\nb\\u{1b}[2J\\r\\tc\\u{85}d\\u{2028}e"),
            "{text:?}"
        );
        // a plain record is written as it is
        let rec = Record::builder()
            .level(log::Level::Warn)
            .args(format_args!("plain 'text' \\ ü"))
            .build();
        lg.log(&rec);
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.ends_with(": plain 'text' \\ ü\n"), "{text:?}");
    }

    #[test]
    fn lazy_open() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("lazy.log");
        let lg = FileLogger::new(p.clone(), LevelFilter::Warn, 1 << 20, 1);
        let rec = Record::builder()
            .level(log::Level::Info)
            .args(format_args!("x"))
            .build();
        lg.log(&rec);
        assert!(!p.exists(), "filtered records must not create the file");
        let rec = Record::builder()
            .level(log::Level::Warn)
            .args(format_args!("y"))
            .build();
        lg.log(&rec);
        assert!(std::fs::read_to_string(&p).unwrap().contains("WARN"));
    }

    /// `one_line` at its edges: nothing to escape is borrowed as it is (an
    /// empty message too), every C0 and C1 control, DEL and both Unicode
    /// separators are written out, printable text around them (also
    /// non-ASCII, a backslash) stays.
    #[test]
    fn one_line_escapes_every_control_and_separator_and_nothing_else() {
        use std::borrow::Cow;
        assert!(matches!(one_line(""), Cow::Borrowed("")));
        assert!(matches!(
            one_line("plain ü \\ \u{a0}"),
            Cow::Borrowed("plain ü \\ \u{a0}")
        ));
        let controls: Vec<char> = (0u32..0x20)
            .chain(0x7f..0xa0)
            .filter_map(char::from_u32)
            .chain(['\u{2028}', '\u{2029}'])
            .collect();
        for c in controls {
            let s = format!("a{c}b");
            let out = one_line(&s);
            assert!(!out.contains(c), "{c:?}: {out:?}");
            assert_eq!(out, format!("a{}b", c.escape_default()), "{c:?}");
            assert_eq!(out.lines().count(), 1, "{c:?}");
        }
        // only the escaped characters change, wherever they are
        assert_eq!(one_line("\n"), "\\n");
        assert_eq!(one_line("\u{2029}x\u{2029}"), "\\u{2029}x\\u{2029}");
    }

    /// A very long message with line breaks is one line of the log, all
    /// of it; an empty one and a target with a line break are one line too.
    #[test]
    fn long_and_empty_messages_and_odd_targets_are_one_line_each() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("long.log");
        let lg = FileLogger::new(p.clone(), LevelFilter::Info, 1 << 24, 1);
        let long = "x\n".repeat(100_000);
        lg.log(
            &Record::builder()
                .level(log::Level::Warn)
                .target("t")
                .args(format_args!("{long}"))
                .build(),
        );
        lg.log(
            &Record::builder()
                .level(log::Level::Warn)
                .target("t")
                .args(format_args!(""))
                .build(),
        );
        lg.log(
            &Record::builder()
                .level(log::Level::Warn)
                .target("bad\ntarget")
                .args(format_args!("m"))
                .build(),
        );
        let text = std::fs::read_to_string(&p).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3, "{}", &text[..200]);
        assert!(lines[0].ends_with(&"x\\n".repeat(100_000)));
        assert!(lines[1].ends_with(" t: "), "{:?}", lines[1]);
        assert!(lines[2].ends_with(" bad\\ntarget: m"), "{:?}", lines[2]);
    }
}
