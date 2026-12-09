//! Attaching to another machine's session without waiting for a login
//! shell there (`docs/multi-machine.md` section 13).
//!
//! An attach is `ssh -tt` to the other machine: a new session on the
//! shared connection, the login shell with its startup files, then
//! agent-swarm, then tmux. On a machine whose shell startup takes a second
//! (or now and then ten) the person looks at an empty screen for that
//! long. A **standby** is that same client started ahead of time, on a
//! terminal of its own (a pty made here), running `api standby` there:
//! agent-swarm is loaded and waits for one line, the session to attach to.
//! When the person opens a session, the line is sent and the pty is
//! joined to the real terminal ([`Standby::attach`]) until the client
//! ends. Everything slow has happened before.
//!
//! * Never needed: without a standby that is ready (none yet, one that
//!   died, an agent-swarm there without `api standby`, `[ssh] channel =
//!   false`) the attach is made as before.
//! * Never logs in: the standby's client passes the guard like every
//!   background call and uses the open connection only. It holds one of
//!   the connection's sessions while it waits.
//! * One per machine, made anew after each use, at the machine's next
//!   poll ([`Standbys::prepare`]). One that could not get ready is not
//!   tried again for [`RETRY`].
//! * It ends with the TUI (the pty closes), with the connection, or when
//!   it is dropped.

use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io::{self, Read};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
use rustix::termios::{OptionalActions, Winsize, tcgetattr, tcsetattr, tcsetwinsize};

use crate::cli::remote::{STANDBY_MARKER, standby_line};
use crate::core::perf;
use crate::core::ssh::{Remote, Ssh};

/// After a standby that could not get ready (or died right away): how
/// long before another is tried.
pub const RETRY: Duration = Duration::from_secs(60);

/// After a standby that was ready ended by itself (the connection went):
/// how long before another is tried.
const RETRY_AFTER_READY: Duration = Duration::from_secs(5);

/// How often the joined terminals are looked at for a new size.
const SIZE_POLL: Duration = Duration::from_millis(200);

/// Most of the client's stderr kept (its end).
const STDERR_MAX: usize = 64 << 10;

/// How long the client's stderr is waited for once it exited.
const STDERR_GRACE: Duration = Duration::from_millis(500);

/// Most of a line kept while the ready line is looked for.
const MAX_LINE: usize = 4096;

const WAITING: u8 = 0;
const READY: u8 = 1;
const DEAD: u8 = 2;

fn locked<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The size of the real terminal, as a pty's.
fn real_size() -> Option<Winsize> {
    let (cols, rows) = crossterm::terminal::size().ok()?;
    Some(Winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    })
}

/// A client waiting on its own pty for the session to attach to.
pub struct Standby {
    child: Child,
    /// Our side of the pty.
    master: OwnedFd,
    state: Arc<AtomicU8>,
    stderr: mpsc::Receiver<String>,
    size: Option<Winsize>,
    started: Instant,
    /// Whether the other side showed anything since the attach began.
    shown: bool,
}

impl std::fmt::Debug for Standby {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Standby")
            .field("pid", &self.child.id())
            .field("state", &self.state.load(Ordering::SeqCst))
            .finish()
    }
}

/// How an attach through a standby ended.
#[derive(Debug)]
pub struct Ended {
    /// The client's exit status (`None`: ended by a signal).
    pub code: Option<i32>,
    /// The end of the client's own messages.
    pub stderr: String,
    /// Whether the other side showed anything after the session was
    /// named (`false` with a failure: the standby was dead already, and
    /// the attach is worth making the usual way).
    pub shown: bool,
    /// This side's own failure while the terminals were joined (the
    /// client was ended).
    pub broken: Option<String>,
}

impl Standby {
    /// Start the client for `remote` on a new pty of the real terminal's
    /// size. Nothing waits here: whether it gets ready is seen later.
    fn start(ssh: &Ssh, remote: &Remote) -> io::Result<Standby> {
        let other = |e: crate::core::ssh::SshError| io::Error::other(e.to_string());
        let cmd = ssh
            .attach_command(remote, &standby_line(&remote.bin))
            .map_err(other)?;
        Standby::spawn(cmd)
    }

    /// Start `cmd` (the client) on a new pty.
    pub fn spawn(mut cmd: Command) -> io::Result<Standby> {
        let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC)?;
        grantpt(&master)?;
        unlockpt(&master)?;
        let name = ptsname(&master, Vec::new())?;
        let name = name
            .to_str()
            .map_err(|_| io::Error::other("pty name is not UTF-8"))?;
        let slave = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(rustix::fs::OFlags::NOCTTY.bits() as i32)
            .open(name)?;
        // Raw from the start (the client makes it so anyway, and puts
        // this back when it ends): nothing written to the pty is ever
        // echoed back as if the other side had said it.
        let mut raw = tcgetattr(&slave)?;
        raw.make_raw();
        tcsetattr(&slave, OptionalActions::Now, &raw)?;
        let size = real_size();
        if let Some(s) = size {
            tcsetwinsize(&master, s)?;
        }
        // (a process group of its own: a Ctrl-C at the real terminal is
        // not for it, and it is ended as a group)
        cmd.stdin(Stdio::from(slave.try_clone()?))
            .stdout(Stdio::from(slave))
            .stderr(Stdio::piped())
            .process_group(0);
        let mut child = cmd.spawn()?;
        // (our copies of the other side of the pty go with `cmd`: the end
        // of the client is then the end of what can be read here)
        drop(cmd);
        let state = Arc::new(AtomicU8::new(WAITING));
        let (tx, rx) = mpsc::channel();
        if let Some(err) = child.stderr.take() {
            let _ = std::thread::Builder::new()
                .name("agent-swarm-standby".into())
                .spawn(move || {
                    let _ = tx.send(read_tail(err, STDERR_MAX));
                });
        }
        let sb = Standby {
            child,
            master,
            state,
            stderr: rx,
            size,
            started: Instant::now(),
            shown: false,
        };
        sb.watch_for_ready()?;
        Ok(sb)
    }

    /// Read what the client prints until the ready line of `api standby`
    /// (whatever a login shell printed before it is dropped), on a thread
    /// that ends there; after it nothing is read until the attach.
    fn watch_for_ready(&self) -> io::Result<()> {
        let master = self.master.try_clone()?;
        let state = Arc::clone(&self.state);
        let started = self.started;
        std::thread::Builder::new()
            .name("agent-swarm-standby".into())
            .spawn(move || {
                // (one byte at a time: nothing after the line's end may
                // be taken, it belongs to the attach)
                let marker = STANDBY_MARKER.as_bytes();
                let mut line: Vec<u8> = Vec::new();
                let mut byte = [0u8; 1];
                loop {
                    match rustix::io::read(&master, &mut byte) {
                        Ok(1) => {}
                        Err(rustix::io::Errno::INTR) => continue,
                        _ => {
                            state.store(DEAD, Ordering::SeqCst);
                            return;
                        }
                    }
                    if byte[0] != b'\n' {
                        if line.len() < MAX_LINE {
                            line.push(byte[0]);
                        }
                        continue;
                    }
                    if contains(&line, marker) {
                        perf::record("ssh.standby_ready", started.elapsed());
                        state.store(READY, Ordering::SeqCst);
                        return;
                    }
                    line.clear();
                }
            })
            .map(|_| ())
    }

    /// Whether `api standby` there said that it waits.
    pub fn ready(&self) -> bool {
        self.state.load(Ordering::SeqCst) == READY
    }

    /// Whether the client still runs.
    fn alive(&mut self) -> bool {
        self.state.load(Ordering::SeqCst) != DEAD && matches!(self.child.try_wait(), Ok(None))
    }

    /// Attach to session `id` there: send it, then join the pty to the
    /// real terminal (in raw mode: every key goes to the other side) until
    /// the client ends. The caller has left the TUI's screen and nothing
    /// else reads the terminal. An error is this side's own failure before
    /// or while joining (the client is ended).
    pub fn attach(mut self, id: &str) -> io::Result<Ended> {
        self.resize();
        crossterm::terminal::enable_raw_mode()?;
        let ended = self.attach_with(id, io::stdin(), io::stdout(), true);
        let _ = crossterm::terminal::disable_raw_mode();
        ended
    }

    /// [`Standby::attach`] between `input` and `output` (`follow`: the
    /// pty follows the real terminal's size).
    pub fn attach_with(
        &mut self,
        id: &str,
        input: impl AsFd,
        output: impl AsFd,
        follow: bool,
    ) -> io::Result<Ended> {
        let start = Instant::now();
        write_all(&self.master, format!("{id}\n").as_bytes())?;
        // (a failure from here on is not the caller's to make good by
        // attaching again: the session may have been shown and used)
        let broken = self.join(input, output, follow, start).err();
        if broken.is_some() {
            self.end_client();
        }
        let status = self.child.wait()?;
        let stderr = self.stderr.recv_timeout(STDERR_GRACE).unwrap_or_default();
        Ok(Ended {
            code: status.code(),
            stderr,
            shown: self.shown,
            broken: broken.map(|e| e.to_string()),
        })
    }

    /// Give the pty the real terminal's size when it differs, and tell the
    /// client (it has no terminal that would signal it).
    fn resize(&mut self) {
        let now = real_size();
        if now.is_none() || same_size(now, self.size) {
            return;
        }
        if let Some(s) = now {
            if tcsetwinsize(&self.master, s).is_ok() {
                self.size = now;
                let _ = rustix::process::kill_process(
                    rustix::process::Pid::from_child(&self.child),
                    rustix::process::Signal::WINCH,
                );
            }
        }
    }

    /// End the client and what it started here, if it still runs.
    fn end_client(&mut self) {
        // (not yet collected: its pid, the id of its group, is still its
        // own)
        if matches!(self.child.try_wait(), Ok(None)) {
            let _ = rustix::process::kill_process_group(
                rustix::process::Pid::from_child(&self.child),
                rustix::process::Signal::KILL,
            );
            let _ = self.child.kill();
        }
    }

    /// Copy what the pty has right now to `stdout` (the client is gone:
    /// whoever else holds the pty's other side says nothing more).
    fn drain(&mut self, stdout: impl AsFd, buf: &mut [u8]) -> io::Result<()> {
        let none = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        loop {
            let ready = {
                let mut fds = [PollFd::new(&self.master, PollFlags::IN)];
                match poll(&mut fds, Some(&none)) {
                    Ok(_) => fds[0].revents().contains(PollFlags::IN),
                    Err(rustix::io::Errno::INTR) => continue,
                    Err(_) => false,
                }
            };
            if !ready {
                return Ok(());
            }
            match rustix::io::read(&self.master, &mut *buf) {
                Ok(n) if n > 0 => {
                    self.shown = true;
                    write_all(&stdout, &buf[..n])?;
                }
                Err(rustix::io::Errno::INTR) => {}
                _ => return Ok(()),
            }
        }
    }

    /// Copy `stdin` (the real terminal's input) to the pty and the pty's
    /// output to `stdout` until the client ended (its side of the pty
    /// closed, or it exited while the shared connection still holds that
    /// side). Input that ends (the real terminal is gone) ends the client:
    /// nothing else would, it has a terminal of its own.
    fn join(
        &mut self,
        stdin: impl AsFd,
        stdout: impl AsFd,
        follow: bool,
        start: Instant,
    ) -> io::Result<()> {
        let mut buf = vec![0u8; 64 << 10];
        let tick = Timespec {
            tv_sec: 0,
            tv_nsec: i64::try_from(SIZE_POLL.as_nanos()).unwrap_or(200_000_000),
        };
        loop {
            let (input, output) = {
                let mut fds = [
                    PollFd::new(&stdin, PollFlags::IN),
                    PollFd::new(&self.master, PollFlags::IN),
                ];
                match poll(&mut fds, Some(&tick)) {
                    Ok(_) => {}
                    Err(rustix::io::Errno::INTR) => continue,
                    Err(e) => return Err(e.into()),
                }
                (fds[0].revents(), fds[1].revents())
            };
            if output.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR) {
                match rustix::io::read(&self.master, &mut buf) {
                    // (the client closed its side: EIO on Linux)
                    Ok(0) | Err(rustix::io::Errno::IO) => return Ok(()),
                    Ok(n) => {
                        if !self.shown {
                            self.shown = true;
                            perf::record("tui.attach_standby", start.elapsed());
                        }
                        write_all(&stdout, &buf[..n])?;
                    }
                    Err(rustix::io::Errno::INTR | rustix::io::Errno::AGAIN) => {}
                    Err(e) => return Err(e.into()),
                }
            } else if matches!(self.child.try_wait(), Ok(Some(_))) {
                return self.drain(&stdout, &mut buf);
            }
            if input.contains(PollFlags::IN) {
                match rustix::io::read(&stdin, &mut buf) {
                    Ok(0) => {
                        self.end_client();
                        return Ok(());
                    }
                    Ok(n) => write_all(&self.master, &buf[..n])?,
                    Err(rustix::io::Errno::INTR | rustix::io::Errno::AGAIN) => {}
                    Err(e) => return Err(e.into()),
                }
            } else if input.intersects(PollFlags::HUP | PollFlags::ERR | PollFlags::NVAL) {
                self.end_client();
                return Ok(());
            }
            if follow {
                self.resize();
            }
        }
    }
}

impl Drop for Standby {
    fn drop(&mut self) {
        self.end_client();
        let _ = self.child.wait();
    }
}

fn same_size(a: Option<Winsize>, b: Option<Winsize>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.ws_row == b.ws_row && a.ws_col == b.ws_col,
        (None, None) => true,
        _ => false,
    }
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

fn write_all(fd: impl AsFd, mut data: &[u8]) -> io::Result<()> {
    while !data.is_empty() {
        match rustix::io::write(&fd, data) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => data = &data[n..],
            Err(rustix::io::Errno::INTR) => {}
            Err(rustix::io::Errno::AGAIN) => std::thread::sleep(Duration::from_millis(1)),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

/// Read `r` to its end, keeping the last `max` bytes (lossy UTF-8).
fn read_tail(mut r: impl Read, max: usize) -> String {
    let mut kept: Vec<u8> = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                kept.extend_from_slice(&buf[..n]);
                if kept.len() > max {
                    let cut = kept.len() - max;
                    kept.drain(..cut);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&kept).into_owned()
}

enum Slot {
    Live(Standby),
    /// None before this time.
    Wait(Instant),
}

/// The standbys of one TUI, one per machine.
pub struct Standbys {
    ssh: Ssh,
    slots: Mutex<HashMap<String, Slot>>,
    /// Set by [`Standbys::close_all`]: none is made any more.
    closed: AtomicBool,
}

impl std::fmt::Debug for Standbys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Standbys").finish_non_exhaustive()
    }
}

impl Standbys {
    /// `ssh`: a client made with [`Ssh::with_channel`]; with `[ssh]
    /// channel = false` no standby is ever made.
    pub fn new(ssh: Ssh) -> Standbys {
        Standbys {
            ssh,
            slots: Mutex::new(HashMap::new()),
            closed: AtomicBool::new(false),
        }
    }

    /// Make sure a standby for `remote` exists or is on its way; called
    /// whenever the machine answered (its connection is open). Does not
    /// wait: at most it starts one process.
    pub fn prepare(&self, remote: &Remote) {
        if !self.ssh.uses_channel() {
            return;
        }
        let mut slots = locked(&self.slots);
        // (looked at under the lock: none is started after `close_all`)
        if self.closed.load(Ordering::SeqCst) {
            return;
        }
        let now = Instant::now();
        match slots.get_mut(&remote.name) {
            Some(Slot::Live(sb)) => {
                if sb.alive() {
                    return;
                }
                let retry = if sb.ready() { RETRY_AFTER_READY } else { RETRY };
                log::debug!(
                    "standby for {} ended (next try in {} s)",
                    remote.name,
                    retry.as_secs()
                );
                slots.insert(remote.name.clone(), Slot::Wait(now + retry));
                return;
            }
            Some(Slot::Wait(t)) if now < *t => return,
            _ => {}
        }
        let slot = match Standby::start(&self.ssh, remote) {
            Ok(sb) => Slot::Live(sb),
            Err(e) => {
                log::debug!("no standby for {}: {e}", remote.name);
                Slot::Wait(now + RETRY)
            }
        };
        slots.insert(remote.name.clone(), slot);
    }

    /// The standby of machine `host`, if it is ready right now (it is then
    /// the caller's; the next [`Standbys::prepare`] makes a new one).
    pub fn take_ready(&self, host: &str) -> Option<Standby> {
        let mut slots = locked(&self.slots);
        let usable = match slots.get_mut(host) {
            Some(Slot::Live(sb)) => sb.ready() && sb.alive(),
            _ => false,
        };
        if !usable {
            return None;
        }
        match slots.remove(host) {
            Some(Slot::Live(sb)) => Some(sb),
            _ => None,
        }
    }

    /// End every standby, and make no more (at the quit; a worker left
    /// behind may still hold this and call [`Standbys::prepare`]).
    pub fn close_all(&self) {
        let mut slots = locked(&self.slots);
        self.closed.store(true, Ordering::SeqCst);
        slots.clear();
    }
}

#[cfg(test)]
mod tests;
