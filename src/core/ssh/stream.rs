//! The viewing side of the channel ([`crate::core::serve`]): one
//! long-lived `api serve` per machine and process, over the open shared
//! connection, so that a call costs a round trip and a process start there
//! instead of a new ssh session and a login shell.
//!
//! [`call`] is used by [`Ssh::try_run`] of a client made with
//! [`Ssh::with_channel`]. It never logs in (the channel's client passes
//! the guard like every background call) and never makes a call slower or
//! less sure than before:
//!
//! * No channel (the agent-swarm there does not know `api serve`, another
//!   call is opening it right now, it refused the request, or opening it
//!   failed a moment ago): [`Outcome::Unavailable`], and the caller runs
//!   the call by itself, as before. Nothing was run there.
//! * A channel that ends while a call waits fails that call (it may have
//!   run), and the next call opens a new one.
//! * A call that runs into its time limit fails as before; the channel is
//!   dropped (calls already waiting on it still get their answers) and the
//!   next call opens a new one.
//!
//! Channels are kept per control path for the whole process: the machine
//! watchers, the previews and the actions of one TUI share one.

use std::collections::HashMap;
use std::io::{BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::{Duration, Instant};

use super::{
    CANCEL_POLL, Check, MAX_ERROR_TEXT, Output, Remote, RunError, Ssh, SshError, kill, kill_group,
    ms, remote_command,
};
use crate::core::perf;
use crate::core::serve::{self, Answer, Hello, Line, Request};

/// After the channel could not be opened because the connection did not
/// take it (ssh's own exit 255): how long calls run by themselves before
/// one tries again.
const RETRY_AFTER_SSH: Duration = Duration::from_secs(5);

/// After the channel could not be opened for another reason (no `api
/// serve` there, no hello in time, another format), or ended right after
/// it was opened: how long before one tries again.
const RETRY_AFTER_OTHER: Duration = Duration::from_secs(60);

/// A channel that ends sooner than this after its hello counts as one that
/// could not be opened (no new one at every call).
const YOUNG: Duration = Duration::from_secs(10);

/// How long a client whose output ended without a hello gets to exit
/// before it is ended (something it started may hold it).
const EXIT_GRACE: Duration = Duration::from_millis(300);

/// Longest line read from the channel: an answer with both streams full,
/// escaped as JSON, stays far below it.
const MAX_LINE: usize = 400 << 20;

/// What [`call`] gave.
pub(super) enum Outcome {
    /// The command ran there; its exit status and output.
    Done(Output),
    /// No channel for this call, and nothing was run: run it directly.
    Unavailable,
    Failed(RunError),
}

fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Default)]
struct State {
    waiters: HashMap<u64, mpsc::Sender<Answer>>,
    /// The channel's output ended (or was not readable any more).
    closed: bool,
    /// At least one answer came.
    answered: bool,
    /// The end of what the client printed on stderr.
    stderr: String,
}

struct Stream {
    child: Mutex<Child>,
    stdin: Mutex<Option<ChildStdin>>,
    state: Arc<Mutex<State>>,
    next_id: AtomicU64,
    /// The child runs in a process group of its own.
    group: bool,
    dest: String,
    bin: String,
    opened: Instant,
}

impl Stream {
    fn closed(&self) -> bool {
        locked(&self.state).closed
    }

    /// Opened only a moment ago.
    fn young(&self) -> bool {
        self.opened.elapsed() < YOUNG
    }

    fn serves(&self, host: &Remote) -> bool {
        self.dest == host.dest && self.bin == host.bin
    }

    /// End the client now (the command there sees its stdin end).
    fn shutdown(&self) {
        locked(&self.stdin).take();
        let mut child = locked(&self.child);
        if self.group {
            kill_group(&mut child);
        } else {
            kill(&mut child);
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.shutdown();
    }
}

enum Slot {
    /// A call is opening the channel right now. The flag is set when the
    /// channel was closed meanwhile: what is being opened is not kept.
    Opening(Arc<AtomicBool>),
    Live(Arc<Stream>),
    /// No channel before this time.
    Wait(Instant),
}

static REGISTRY: LazyLock<Mutex<HashMap<PathBuf, Slot>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Puts the slot of a channel being opened into its final state, whatever
/// way the opening ends.
struct Opening<'a> {
    cp: &'a Path,
    closed: Arc<AtomicBool>,
    result: Option<Slot>,
}

impl Opening<'_> {
    /// Put `slot` in place of this opening. `false`: the channel was
    /// closed meanwhile (or the slot is no longer this opening's), and
    /// `slot` is dropped; the slot of a closed opening is cleared.
    fn settle(&self, slot: Slot) -> bool {
        let mut reg = locked(&REGISTRY);
        let mine =
            matches!(reg.get(self.cp), Some(Slot::Opening(f)) if Arc::ptr_eq(f, &self.closed));
        if !mine {
            return false;
        }
        if self.closed.load(Ordering::SeqCst) {
            reg.remove(self.cp);
            return false;
        }
        reg.insert(self.cp.to_path_buf(), slot);
        true
    }
}

impl Drop for Opening<'_> {
    fn drop(&mut self) {
        // (only when the opening ended without settling: a panic)
        if let Some(slot) = self.result.take() {
            self.settle(slot);
        }
    }
}

/// Take `stream` out of the registry if it is still the one at `cp`.
/// `failed`: it is of no use as it is (it ended right after it was
/// opened, or it never answered a call): not opened again at once.
fn evict(cp: &Path, stream: &Arc<Stream>, failed: bool) {
    let mut reg = locked(&REGISTRY);
    if let Some(Slot::Live(s)) = reg.get(cp) {
        if Arc::ptr_eq(s, stream) {
            if failed {
                reg.insert(
                    cp.to_path_buf(),
                    Slot::Wait(Instant::now() + RETRY_AFTER_OTHER),
                );
            } else {
                reg.remove(cp);
            }
        }
    }
}

/// End the channel at `cp`, if any (a call waiting on it fails).
pub(super) fn close(cp: &Path) {
    let slot = {
        let mut reg = locked(&REGISTRY);
        if let Some(Slot::Opening(closed)) = reg.get(cp) {
            // Its opener clears the slot and drops what it opened.
            closed.store(true, Ordering::SeqCst);
            return;
        }
        reg.remove(cp)
    };
    if let Some(Slot::Live(s)) = slot {
        s.shutdown();
    }
}

/// End every channel whose control path is in `dir`.
pub(super) fn close_all(dir: &Path) {
    let keys: Vec<PathBuf> = locked(&REGISTRY)
        .keys()
        .filter(|k| k.starts_with(dir))
        .cloned()
        .collect();
    for k in keys {
        close(&k);
    }
}

/// Whether a channel to `cp` is open (for tests and `doctor`).
pub(super) fn is_open(cp: &Path) -> bool {
    matches!(locked(&REGISTRY).get(cp), Some(Slot::Live(s)) if !s.closed())
}

enum OpenError {
    Unavailable,
    Failed(SshError),
}

/// The channel to `host`, opened if there is none and one may be tried.
fn get(ssh: &Ssh, host: &Remote, cp: &Path, deadline: Instant) -> Result<Arc<Stream>, OpenError> {
    let closed = {
        let mut reg = locked(&REGISTRY);
        match reg.get(cp) {
            Some(Slot::Live(s)) if !s.closed() && s.serves(host) => return Ok(Arc::clone(s)),
            Some(Slot::Opening(_)) => return Err(OpenError::Unavailable),
            Some(Slot::Wait(t)) if Instant::now() < *t => return Err(OpenError::Unavailable),
            Some(Slot::Live(s)) if s.serves(host) && s.opened.elapsed() < YOUNG => {
                // It ended right after it was opened: not again at once.
                reg.insert(
                    cp.to_path_buf(),
                    Slot::Wait(Instant::now() + RETRY_AFTER_OTHER),
                );
                return Err(OpenError::Unavailable);
            }
            _ => {}
        }
        let closed = Arc::new(AtomicBool::new(false));
        reg.insert(cp.to_path_buf(), Slot::Opening(Arc::clone(&closed)));
        closed
    };
    let mut opening = Opening {
        cp,
        closed,
        result: Some(Slot::Wait(Instant::now() + RETRY_AFTER_OTHER)),
    };
    let start = Instant::now();
    let opened = open(ssh, host, cp, deadline);
    opening.result = None;
    match opened {
        Ok(s) => {
            let s = Arc::new(s);
            if !opening.settle(Slot::Live(Arc::clone(&s))) {
                // Closed while it was being opened: not used.
                return Err(OpenError::Unavailable);
            }
            perf::record("ssh.channel_open", start.elapsed());
            log::info!(
                "ssh: channel to {} open ({} ms)",
                host.name,
                ms(start.elapsed())
            );
            Ok(s)
        }
        Err((retry, e)) => {
            log::debug!(
                "ssh: no channel to {} (calls run one by one; next try in {} s)",
                host.name,
                retry.as_secs()
            );
            opening.settle(Slot::Wait(Instant::now() + retry));
            Err(e)
        }
    }
}

/// Start `api serve` there and wait for its hello. An error comes with how
/// long to wait before the next try.
fn open(
    ssh: &Ssh,
    host: &Remote,
    cp: &Path,
    deadline: Instant,
) -> Result<Stream, (Duration, OpenError)> {
    // `--self <bin>`: each call there runs the program by the path this
    // machine names it (expanded by the shell there like the program
    // word itself), so a link or a wrapper script stays in use.
    let prog = remote_command(&host.bin, &[]);
    let line = format!("{prog} api serve --self {prog}");
    let args = ssh.guarded_args(host, cp, &line, false);
    let group = ssh.own_group();
    let mut cmd = Command::new(&ssh.binary);
    cmd.args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = ssh
        .spawn(&mut cmd, group)
        .map_err(|e| (RETRY_AFTER_OTHER, OpenError::Failed(e)))?;
    let state = Arc::new(Mutex::new(State::default()));
    let (hello_tx, hello_rx) = mpsc::channel::<Hello>();
    if let Some(out) = child.stdout.take() {
        read_answers(out, Arc::clone(&state), hello_tx);
    }
    if let Some(err) = child.stderr.take() {
        read_stderr(err, Arc::clone(&state));
    }
    let stream = Stream {
        stdin: Mutex::new(child.stdin.take()),
        child: Mutex::new(child),
        state,
        next_id: AtomicU64::new(1),
        group,
        dest: host.dest.clone(),
        bin: host.bin.clone(),
        opened: Instant::now(),
    };
    // (an error return drops `stream`, which ends the client)
    loop {
        if ssh.cancelled() {
            return Err((
                Duration::ZERO,
                OpenError::Failed(SshError::Cancelled {
                    host: host.name.clone(),
                }),
            ));
        }
        let now = Instant::now();
        if now >= deadline {
            return Err((RETRY_AFTER_OTHER, OpenError::Unavailable));
        }
        match hello_rx.recv_timeout(CANCEL_POLL.min(deadline - now)) {
            Ok(h) if h.serve == serve::PROTO => return Ok(stream),
            Ok(_) => return Err((RETRY_AFTER_OTHER, OpenError::Unavailable)),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                // It ended without a hello: ssh's own failure (no
                // connection, no session), or an agent-swarm there
                // without `api serve`.
                // (something it started may still hold the client: it gets
                // a moment to exit, then dropping `stream` ends it)
                let until = Instant::now() + EXIT_GRACE;
                let code = loop {
                    match locked(&stream.child).try_wait() {
                        Ok(Some(s)) => break s.code(),
                        Ok(None) if Instant::now() < until && !ssh.cancelled() => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        _ => break None,
                    }
                };
                let retry = if code == Some(255) {
                    RETRY_AFTER_SSH
                } else {
                    RETRY_AFTER_OTHER
                };
                return Err((retry, OpenError::Unavailable));
            }
        }
    }
}

/// Read the channel's lines: the hello first (given to `hello`), then
/// answers, each handed to the call that waits for it. At the end every
/// waiting call is let go.
fn read_answers(
    out: impl Read + Send + 'static,
    state: Arc<Mutex<State>>,
    hello: mpsc::Sender<Hello>,
) {
    let end = Arc::clone(&state);
    let spawned = std::thread::Builder::new()
        .name("agent-swarm-channel".into())
        .spawn(move || {
            let mut hello = Some(hello);
            let mut r = BufReader::with_capacity(64 << 10, out);
            while let Line::Text(line) = serve::read_line(&mut r, MAX_LINE) {
                let Some(json) = serve::payload(&line) else {
                    continue;
                };
                if hello.is_some() {
                    if let Ok(h) = serde_json::from_str::<Hello>(json) {
                        if let Some(tx) = hello.take() {
                            let _ = tx.send(h);
                        }
                    }
                    continue;
                }
                let Ok(a) = serde_json::from_str::<Answer>(json) else {
                    // An answer that cannot be read: its call would wait
                    // for nothing. End the channel.
                    break;
                };
                let waiter = {
                    let mut s = locked(&state);
                    s.answered = true;
                    s.waiters.remove(&a.id)
                };
                if let Some(tx) = waiter {
                    let _ = tx.send(a);
                }
            }
            let mut s = locked(&state);
            s.closed = true;
            s.waiters.clear();
        });
    if spawned.is_err() {
        let mut s = locked(&end);
        s.closed = true;
        s.waiters.clear();
    }
}

/// Keep the end of the client's stderr (ssh's own messages, and what the
/// command there printed outside its answers).
fn read_stderr(mut err: impl Read + Send + 'static, state: Arc<Mutex<State>>) {
    let _ = std::thread::Builder::new()
        .name("agent-swarm-channel".into())
        .spawn(move || {
            let mut chunk = [0u8; 4096];
            loop {
                match err.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let mut s = locked(&state);
                        s.stderr.push_str(&String::from_utf8_lossy(&chunk[..n]));
                        if s.stderr.len() > 2 * MAX_ERROR_TEXT {
                            let mut cut = s.stderr.len() - MAX_ERROR_TEXT;
                            while !s.stderr.is_char_boundary(cut) {
                                cut += 1;
                            }
                            s.stderr.drain(..cut);
                        }
                    }
                }
            }
        });
}

fn started(error: SshError) -> Outcome {
    Outcome::Failed(RunError {
        error,
        started: true,
    })
}

fn unsent(error: SshError) -> Outcome {
    Outcome::Failed(RunError {
        error,
        started: false,
    })
}

/// `host`'s agent-swarm with `args` over the channel at `cp`, under
/// `timeout` (which includes opening the channel when this call does it).
pub(super) fn call(
    ssh: &Ssh,
    host: &Remote,
    cp: &Path,
    args: &[String],
    stdin: Option<&[u8]>,
    timeout: Duration,
) -> Outcome {
    let start = Instant::now();
    let deadline = start + timeout;
    if ssh.cancelled() {
        return unsent(SshError::Cancelled {
            host: host.name.clone(),
        });
    }
    let stdin = match stdin.map(std::str::from_utf8) {
        None => None,
        Some(Ok(s)) => Some(s.to_string()),
        // (the channel carries text)
        Some(Err(_)) => return Outcome::Unavailable,
    };
    let stream = match get(ssh, host, cp, deadline) {
        Ok(s) => s,
        Err(OpenError::Unavailable) => return Outcome::Unavailable,
        Err(OpenError::Failed(e)) => return unsent(e),
    };
    let id = stream.next_id.fetch_add(1, Ordering::SeqCst);
    let (tx, rx) = mpsc::channel::<Answer>();
    {
        let mut s = locked(&stream.state);
        if s.closed {
            drop(s);
            evict(cp, &stream, stream.young());
            return Outcome::Unavailable;
        }
        s.waiters.insert(id, tx);
    }
    let line = match serde_json::to_string(&Request {
        id,
        args: args.to_vec(),
        stdin,
    }) {
        Ok(l) => l + "\n",
        Err(_) => {
            locked(&stream.state).waiters.remove(&id);
            return Outcome::Unavailable;
        }
    };
    let sent = match locked(&stream.stdin).as_mut() {
        Some(pipe) => pipe
            .write_all(line.as_bytes())
            .and_then(|()| pipe.flush())
            .is_ok(),
        None => false,
    };
    if !sent {
        // The client is gone: a line that did not arrive whole is not
        // run there.
        locked(&stream.state).waiters.remove(&id);
        evict(cp, &stream, stream.young());
        stream.shutdown();
        return Outcome::Unavailable;
    }
    let answer = loop {
        let now = Instant::now();
        if now >= deadline {
            // A channel that has answered before gets a new start with
            // the next call (this call was slow, or the channel hung
            // just now); one that never answered is left alone for a
            // while, and calls run by themselves.
            let never = {
                let mut st = locked(&stream.state);
                st.waiters.remove(&id);
                !st.answered
            };
            evict(cp, &stream, never);
            perf::record("ssh.timeout", start.elapsed());
            log::debug!(
                "ssh run to {} timed out after {} ms (channel)",
                host.name,
                ms(timeout)
            );
            return started(SshError::Timeout {
                host: host.name.clone(),
                op: "run",
                ms: ms(timeout),
            });
        }
        match rx.recv_timeout(CANCEL_POLL.min(deadline - now)) {
            Ok(a) => break a,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if ssh.cancelled() {
                    locked(&stream.state).waiters.remove(&id);
                    return started(SshError::Cancelled {
                        host: host.name.clone(),
                    });
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                evict(cp, &stream, stream.young());
                let said = super::remote_text(locked(&stream.state).stderr.trim());
                return started(match ssh.check(host) {
                    Ok(Check::Open) => SshError::failed(
                        &host.name,
                        None,
                        &format!(
                            "the channel to agent-swarm there closed before the answer{}{said}",
                            if said.is_empty() { "" } else { ": " }
                        ),
                    ),
                    _ => SshError::NotConnected(host.name.clone()),
                });
            }
        }
    };
    if let Some(why) = &answer.refused {
        if why == serve::REPLACED {
            // Another agent-swarm is at that path now: this channel runs
            // nothing more. The next call opens a new one (this one ends
            // when the calls still waiting on it are done).
            evict(cp, &stream, false);
        }
        return Outcome::Unavailable;
    }
    if let Some(which) = &answer.overflow {
        return started(SshError::protocol(
            &host.name,
            &format!(
                "more than {} MiB of output on {which}",
                serve::MAX_OUTPUT >> 20
            ),
        ));
    }
    perf::record("ssh.channel_call", start.elapsed());
    Outcome::Done(Output {
        stdout: answer.stdout,
        stderr: answer.stderr.trim().to_string(),
        code: answer.code,
    })
}
