//! The channel: one long-lived `agent-swarm api serve` per viewing
//! process and machine, instead of one ssh session, one login shell and
//! one process start per call (`docs/multi-machine.md` section 12).
//!
//! The viewing side ([`crate::core::ssh`]) starts `api serve` once over the
//! open shared connection and keeps its stdin and stdout. It then writes
//! one [`Request`] per line; this side runs its own binary with the
//! request's arguments (no shell; or answers it itself, see `inside` of
//! [`serve`]) and writes one [`Answer`] per line, each
//! starting with [`MARKER`] (so that whatever a login shell printed before
//! the first line is not taken for an answer). The first line is a
//! [`Hello`].
//!
//! It is not a daemon: it has no socket and no state, serves only the
//! pipe it was started on, and ends when that pipe closes (the viewer
//! quit, disconnected, or the connection was lost). Requests run side by
//! side (a slow one does not hold up the others), at most
//! [`MAX_IN_FLIGHT`] at once. A command still running when the pipe closes
//! runs to its end, as a command started by a single ssh call does when
//! its client goes away.
//!
//! When the file at the path it runs is replaced (`host update`), this
//! process runs nothing more: every later request is refused with
//! [`REPLACED`], and the viewer, seeing that, closes this channel (which
//! ends this process) and opens a new one. It never ends by itself, so no
//! request is lost on the way.

use std::io::{BufRead, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Starts every line this side writes.
pub const MARKER: &str = "@agent-swarm-serve@ ";

/// The channel's format. A viewer that sees another one does not use the
/// channel (it runs each call by itself, as before).
pub const PROTO: u32 = 1;

/// Most requests running at once; one more is refused (the viewer then
/// runs that call by itself).
pub const MAX_IN_FLIGHT: usize = 16;

/// Most bytes kept per output stream of one command (as for a single ssh
/// call); the rest is read and dropped, and the answer says so.
pub const MAX_OUTPUT: usize = 32 << 20;

/// Why a request is refused once the file at the path this process runs
/// is another one than at its start. The viewer opens a new channel.
pub const REPLACED: &str = "replaced";

/// Longest request line read; a longer one is skipped.
pub const MAX_REQUEST_BYTES: usize = 8 << 20;

/// How long [`serve`] waits, after its input ended, for requests being
/// answered in this process.
pub const INSIDE_GRACE: Duration = Duration::from_secs(30);

/// How long a finished command's output pipes may stay open (something it
/// started still holds them) before its output is taken as it is.
const PIPE_GRACE: Duration = Duration::from_millis(500);

/// The first line: what answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    /// [`PROTO`].
    pub serve: u32,
    #[serde(default)]
    pub version: String,
}

/// One call: this machine's agent-swarm with `args`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    /// Chosen by the viewer; the answer carries it back.
    pub id: u64,
    pub args: Vec<String>,
    /// Text for the command's stdin (absent: an empty stdin).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdin: Option<String>,
}

/// What one call gave.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Answer {
    pub id: u64,
    /// The command's exit status (absent: ended by a signal, or refused).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<i32>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub stdout: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub stderr: String,
    /// Set: the command was **not** run, and why.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refused: Option<String>,
    /// Set: the command ran, but this stream (`stdout` or `stderr`) gave
    /// more than [`MAX_OUTPUT`] bytes; its text here is cut.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overflow: Option<String>,
}

/// A value as one line of the channel.
pub fn to_line<T: Serialize>(v: &T) -> String {
    // (these types always serialize; an empty object keeps the line a line)
    let json = serde_json::to_string(v).unwrap_or_else(|_| "{}".into());
    format!("{MARKER}{json}\n")
}

/// The JSON of a line of the channel (`None`: not one of its lines).
pub fn payload(line: &str) -> Option<&str> {
    line.trim_end_matches(['\r', '\n']).strip_prefix(MARKER)
}

/// One line read with a limit.
#[derive(Debug, PartialEq, Eq)]
pub enum Line {
    Text(String),
    /// Longer than the limit; read to its end and dropped.
    TooLong,
    Eof,
}

/// Read one line of at most `max` bytes (without its newline; not valid
/// UTF-8 is read lossily). A read error is the end.
pub fn read_line(r: &mut impl BufRead, max: usize) -> Line {
    let mut buf: Vec<u8> = Vec::new();
    let mut too_long = false;
    let mut any = false;
    loop {
        let chunk = match r.fill_buf() {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Line::Eof,
        };
        if chunk.is_empty() {
            if !any {
                return Line::Eof;
            }
            break;
        }
        any = true;
        let (take, done) = match chunk.iter().position(|&b| b == b'\n') {
            Some(i) => (i + 1, true),
            None => (chunk.len(), false),
        };
        if !too_long {
            let text = if done { take - 1 } else { take };
            if buf.len() + text > max {
                too_long = true;
                buf = Vec::new();
            } else {
                buf.extend_from_slice(&chunk[..text]);
            }
        }
        r.consume(take);
        if done {
            break;
        }
    }
    if too_long {
        Line::TooLong
    } else {
        Line::Text(String::from_utf8_lossy(&buf).into_owned())
    }
}

/// The file at `p` (a link followed), to notice when another one takes its
/// place or it is rewritten: device, inode, size, and the times of the
/// last write and of the last change (which a rewrite of the same size
/// with its old write time put back still moves).
pub type FileId = (u64, u64, u64, i64, i64, i64, i64);

/// [`FileId`] of the file at `p` (`None`: there is none to look at).
pub fn file_id(p: &Path) -> Option<FileId> {
    std::fs::metadata(p).ok().map(|m| {
        (
            m.dev(),
            m.ino(),
            m.size(),
            m.mtime(),
            m.mtime_nsec(),
            m.ctime(),
            m.ctime_nsec(),
        )
    })
}

/// Answers a request in the serving process (`None`: run the program).
type Inside = Box<dyn Fn(&Request) -> Option<Answer> + Send + Sync>;

struct Shared<W> {
    out: Mutex<W>,
    in_flight: AtomicUsize,
    exe: PathBuf,
    /// `exe` and every other file whose change counts as "replaced",
    /// each as it was at the start.
    watched: Vec<(PathBuf, Option<FileId>)>,
    /// Requests read whose `inside` has not returned yet.
    deciding: AtomicUsize,
    /// Answers a request in this process (`None`: run `exe` for it).
    inside: Inside,
}

impl<W: Write> Shared<W> {
    fn write(&self, a: &Answer) {
        let line = to_line(a);
        let mut out = self.out.lock().unwrap_or_else(PoisonError::into_inner);
        // (a write that fails means the viewer is gone: stdin ends next)
        let _ = out.write_all(line.as_bytes()).and_then(|()| out.flush());
    }

    fn exe_replaced(&self) -> bool {
        self.watched
            .iter()
            .any(|(p, id)| id.is_some() && file_id(p) != *id)
    }
}

/// Serve requests from `input` until it ends, running `exe` for each and
/// answering on `out`. Once the file at `exe`, or at one of `also` (the
/// serving program itself, where `exe` is a wrapper that starts it), is
/// no longer the one it was at the start, every request is refused
/// ([`REPLACED`]). (A path without a file to look at, a bare name found
/// through `PATH`, is never seen as replaced; each call still runs what
/// `PATH` gives then.)
///
/// `inside` may answer a request in this process instead (what it gives
/// must be what running `exe` would have given: the same exit status and
/// output); `None` runs `exe`. It is called from several threads at once,
/// and a panic in it runs `exe` for that request. What `inside` has
/// begun when `input` ends is waited for (at most [`INSIDE_GRACE`]): it
/// runs in this process, which the caller ends next, where a program run
/// for a request goes on by itself.
pub fn serve<W: Write + Send + 'static>(
    mut input: impl BufRead,
    out: W,
    exe: &Path,
    also: &[PathBuf],
    inside: impl Fn(&Request) -> Option<Answer> + Send + Sync + 'static,
) {
    let shared = Arc::new(Shared {
        out: Mutex::new(out),
        in_flight: AtomicUsize::new(0),
        exe: exe.to_path_buf(),
        watched: std::iter::once(exe)
            .chain(also.iter().map(PathBuf::as_path))
            .map(|p| (p.to_path_buf(), file_id(p)))
            .collect(),
        deciding: AtomicUsize::new(0),
        inside: Box::new(inside),
    });
    let mut replaced = false;
    {
        let hello = to_line(&Hello {
            serve: PROTO,
            version: env!("CARGO_PKG_VERSION").to_string(),
        });
        let mut o = shared.out.lock().unwrap_or_else(PoisonError::into_inner);
        if o.write_all(hello.as_bytes())
            .and_then(|()| o.flush())
            .is_err()
        {
            return;
        }
    }
    loop {
        let line = match read_line(&mut input, MAX_REQUEST_BYTES) {
            Line::Eof => break,
            Line::TooLong => continue,
            Line::Text(l) => l,
        };
        let Ok(req) = serde_json::from_str::<Request>(line.trim()) else {
            continue;
        };
        let id = req.id;
        let refuse = |why: &str| {
            shared.write(&Answer {
                id,
                refused: Some(why.to_string()),
                ..Answer::default()
            });
        };
        replaced = replaced || shared.exe_replaced();
        if replaced {
            refuse(REPLACED);
            continue;
        }
        if shared.in_flight.fetch_add(1, Ordering::SeqCst) >= MAX_IN_FLIGHT {
            shared.in_flight.fetch_sub(1, Ordering::SeqCst);
            refuse("busy");
            continue;
        }
        shared.deciding.fetch_add(1, Ordering::SeqCst);
        let s = Arc::clone(&shared);
        let spawned = std::thread::Builder::new()
            .name("agent-swarm-serve".into())
            .spawn(move || {
                let own =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (s.inside)(&req)))
                        .ok()
                        .flatten();
                s.deciding.fetch_sub(1, Ordering::SeqCst);
                let a = match own {
                    Some(a) => Answer { id: req.id, ..a },
                    None => run(&s.exe, &req),
                };
                s.write(&a);
                s.in_flight.fetch_sub(1, Ordering::SeqCst);
            });
        if spawned.is_err() {
            shared.deciding.fetch_sub(1, Ordering::SeqCst);
            shared.in_flight.fetch_sub(1, Ordering::SeqCst);
            refuse("no thread");
        }
    }
    let until = std::time::Instant::now() + INSIDE_GRACE;
    while shared.deciding.load(Ordering::SeqCst) > 0 && std::time::Instant::now() < until {
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Read `pipe` to its end; keep at most [`MAX_OUTPUT`] bytes in `buf` (the
/// rest is dropped, so the command never waits for a reader, and `over` is
/// set).
fn collect(
    mut pipe: impl Read + Send + 'static,
    buf: Arc<Mutex<Vec<u8>>>,
    over: Arc<AtomicBool>,
    done: mpsc::Sender<()>,
) {
    let _ = std::thread::Builder::new()
        .name("agent-swarm-serve-io".into())
        .spawn(move || {
            let mut chunk = [0u8; 8192];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        let mut b = buf.lock().unwrap_or_else(PoisonError::into_inner);
                        let room = MAX_OUTPUT.saturating_sub(b.len());
                        if n > room {
                            over.store(true, Ordering::SeqCst);
                        }
                        b.extend_from_slice(&chunk[..n.min(room)]);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
            let _ = done.send(());
        });
}

/// Run `exe` with the request's arguments and stdin; its exit status and
/// output. A binary that cannot be started answers like a shell (127 when
/// it is not there, else 126).
pub fn run(exe: &Path, req: &Request) -> Answer {
    let mut cmd = Command::new(exe);
    cmd.args(&req.args)
        .stdin(if req.stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let code = if e.kind() == std::io::ErrorKind::NotFound {
                127
            } else {
                126
            };
            return Answer {
                id: req.id,
                code: Some(code),
                stderr: format!("agent-swarm: cannot run {}: {e}", exe.display()),
                ..Answer::default()
            };
        }
    };
    if let (Some(text), Some(mut pipe)) = (req.stdin.clone(), child.stdin.take()) {
        let _ = std::thread::Builder::new()
            .name("agent-swarm-serve-io".into())
            .spawn(move || {
                let _ = pipe.write_all(text.as_bytes());
            });
    }
    let (tx, rx) = mpsc::channel::<()>();
    let bufs = [
        Arc::new(Mutex::new(Vec::new())),
        Arc::new(Mutex::new(Vec::new())),
    ];
    let overs = [
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    ];
    let mut open = 0;
    if let Some(p) = child.stdout.take() {
        collect(p, bufs[0].clone(), overs[0].clone(), tx.clone());
        open += 1;
    }
    if let Some(p) = child.stderr.take() {
        collect(p, bufs[1].clone(), overs[1].clone(), tx.clone());
        open += 1;
    }
    drop(tx);
    let status = child.wait();
    // The command ended; whatever it started may still hold its pipes.
    let until = std::time::Instant::now() + PIPE_GRACE;
    while open > 0 {
        let left = until.saturating_duration_since(std::time::Instant::now());
        match rx.recv_timeout(left) {
            Ok(()) => open -= 1,
            Err(_) => break,
        }
    }
    let take = |b: &Arc<Mutex<Vec<u8>>>| {
        let buf = b.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8_lossy(&buf).into_owned()
    };
    let overflow = ["stdout", "stderr"]
        .iter()
        .zip(&overs)
        .find(|(_, o)| o.load(Ordering::SeqCst))
        .map(|(name, _)| (*name).to_string());
    match status {
        Ok(s) => Answer {
            id: req.id,
            code: s.code(),
            stdout: take(&bufs[0]),
            stderr: take(&bufs[1]),
            refused: None,
            overflow,
        },
        Err(e) => Answer {
            id: req.id,
            code: Some(126),
            stdout: take(&bufs[0]),
            stderr: format!("agent-swarm: waiting for the command failed: {e}"),
            refused: None,
            overflow,
        },
    }
}

#[cfg(test)]
mod tests;
