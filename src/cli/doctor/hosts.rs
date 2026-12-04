//! `doctor`'s section on other machines (`[hosts.<name>]`): the ssh
//! program, the runtime directory with its control sockets, and each
//! machine's connection. Present only when a machine is configured. It
//! never logs in and never writes: a machine is asked for its version only
//! over a connection that is already open, briefly.
//!
//! Every problem here is a warning: this machine's own sessions work
//! without other machines.

use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use super::Level;
use crate::cli::host::install;
use crate::core::config::Config;
use crate::core::paths::Paths;
use crate::core::ssh::{Check, Remote, Ssh};
use crate::core::util;

/// How long `ssh -V` may take.
const SSH_VERSION_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the output of `ssh -V` is read after it has exited (a wrapper
/// can leave a process behind that holds its pipes).
const PIPE_GRACE: Duration = Duration::from_millis(500);

/// At most this much of each stream of `ssh -V` is kept.
const MAX_VERSION_OUTPUT: usize = 64 * 1024;

/// How long a machine may take to say its version.
const HOST_VERSION_TIMEOUT: Duration = Duration::from_secs(3);

/// The section, through `add`; nothing without `[hosts]`.
pub(super) fn checks(
    config: &Config,
    paths: &Paths,
    add: &mut impl FnMut(&'static str, Level, String),
) {
    if config.hosts.is_empty() {
        return;
    }
    let ssh = Ssh::new(&config.ssh, &paths.runtime_dir);
    match ssh_version(ssh.binary()) {
        Ok(v) => {
            let at = util::which(ssh.binary())
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| ssh.binary().to_string());
            add("ssh", Level::Ok, format!("{at}: {v}"));
        }
        Err(e) => add("ssh", Level::Warn, e),
    }
    let (level, message) = runtime_dir(&paths.runtime_dir, &ssh.socket_dir());
    add("runtime dir", level, message);
    for (name, h) in &config.hosts {
        let host = Remote::new(name, h);
        let (level, message) = host_state(&ssh, &host);
        add(
            "host",
            level,
            format!("{name} (ssh {}): {message}", host.dest),
        );
    }
}

/// `ssh -V` (it connects nowhere): its version line, or why there is none.
fn ssh_version(binary: &str) -> Result<String, String> {
    ssh_version_within(binary, SSH_VERSION_TIMEOUT)
}

/// [`ssh_version`], killed after `timeout` (a parameter for the tests).
fn ssh_version_within(binary: &str, timeout: Duration) -> Result<String, String> {
    let mut child = match Command::new(binary)
        .arg("-V")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(format!(
                "'{binary}' not found; other machines need OpenSSH (or set [ssh] binary)"
            ));
        }
        Err(e) => return Err(format!("running '{binary} -V': {e}")),
    };
    // The pipes are read in threads, so that a process left behind holding
    // them (a wrapper's) does not keep this waiting after the child exited.
    let (tx, rx) = mpsc::channel::<()>();
    let stdout = Arc::new(Mutex::new(Vec::new()));
    let stderr = Arc::new(Mutex::new(Vec::new()));
    let mut open_pipes = 0;
    if let Some(p) = child.stdout.take() {
        read_pipe(p, stdout.clone(), tx.clone());
        open_pipes += 1;
    }
    if let Some(p) = child.stderr.take() {
        read_pipe(p, stderr.clone(), tx.clone());
        open_pipes += 1;
    }
    drop(tx);
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "'{binary} -V' did not answer within {} s (killed)",
                    timeout.as_secs()
                ));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("running '{binary} -V': {e}"));
            }
        }
    };
    let grace = Instant::now() + PIPE_GRACE;
    while open_pipes > 0 {
        let now = Instant::now();
        if now >= grace {
            break;
        }
        match rx.recv_timeout(grace - now) {
            Ok(()) => open_pipes -= 1,
            Err(_) => break,
        }
    }
    let take = |b: &Arc<Mutex<Vec<u8>>>| {
        let buf = b.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        String::from_utf8_lossy(&buf).into_owned()
    };
    // OpenSSH prints its version on stderr.
    let text = format!("{}{}", take(&stderr), take(&stdout));
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    if !status.success() || line.is_empty() {
        return Err(format!(
            "'{binary} -V' failed ({}){}",
            status,
            if line.is_empty() {
                String::new()
            } else {
                format!(": {}", crate::cli::output::clean(line))
            }
        ));
    }
    Ok(crate::cli::output::clean(line).into_owned())
}

/// Read `pipe` to its end into `buf` (at most [`MAX_VERSION_OUTPUT`]
/// bytes kept) in a thread; report the end on `done`.
fn read_pipe(
    mut pipe: impl Read + Send + 'static,
    buf: Arc<Mutex<Vec<u8>>>,
    done: mpsc::Sender<()>,
) {
    std::thread::spawn(move || {
        let mut chunk = [0u8; 4096];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    let mut b = buf
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let room = MAX_VERSION_OUTPUT.saturating_sub(b.len());
                    b.extend_from_slice(&chunk[..n.min(room)]);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        let _ = done.send(());
    });
}

/// The runtime directory and its `ssh` directory: they exist or can be
/// created, and are private to this user (connections refuse them
/// otherwise). Read-only: nothing is created here.
pub(super) fn runtime_dir(dir: &Path, socket_dir: &Path) -> (Level, String) {
    for d in [dir, socket_dir] {
        if let Some(p) = private_dir_problem(d) {
            return (Level::Warn, p);
        }
    }
    if std::fs::symlink_metadata(dir).is_err() {
        return match creatable(dir) {
            Ok(()) => (
                Level::Ok,
                format!(
                    "{} (does not exist yet; the first connection creates it, 0700)",
                    dir.display()
                ),
            ),
            Err(e) => (Level::Warn, e),
        };
    }
    if std::fs::symlink_metadata(socket_dir).is_err() {
        if let Err(e) = creatable(socket_dir) {
            return (Level::Warn, e);
        }
    }
    (Level::Ok, format!("{} (private)", dir.display()))
}

/// Why `d` cannot hold control sockets (`None`: it can, or it does not
/// exist yet). The rules of [`crate::core::ssh::ensure_private_dir`],
/// without creating anything.
pub(super) fn private_dir_problem(d: &Path) -> Option<String> {
    let uid = util::current_uid();
    let link = std::fs::symlink_metadata(d).ok()?;
    if link.file_type().is_symlink() && link.uid() != uid {
        return Some(format!(
            "{} is a symbolic link owned by uid {}, not by you; connections refuse it",
            d.display(),
            link.uid()
        ));
    }
    let meta = match std::fs::metadata(d) {
        Ok(m) => m,
        Err(e) => return Some(format!("{}: {e}", d.display())),
    };
    if !meta.is_dir() {
        return Some(format!(
            "{} is not a directory; connections refuse it",
            d.display()
        ));
    }
    if meta.uid() != uid || meta.mode() & 0o077 != 0 {
        return Some(format!(
            "{} (owner uid {}, mode {:o}) must be yours and closed to others (`chmod 700`); \
             connections refuse it",
            d.display(),
            meta.uid(),
            meta.mode() & 0o7777
        ));
    }
    None
}

/// Whether `d` could be created: its nearest existing parent is a
/// directory this user may write to.
fn creatable(d: &Path) -> Result<(), String> {
    let mut p = d.parent();
    while let Some(dir) = p {
        if std::fs::symlink_metadata(dir).is_ok() {
            let ok = std::fs::metadata(dir).is_ok_and(|m| m.is_dir())
                && rustix::fs::access(
                    dir,
                    rustix::fs::Access::WRITE_OK | rustix::fs::Access::EXEC_OK,
                )
                .is_ok();
            return if ok {
                Ok(())
            } else {
                Err(format!(
                    "{} cannot be created ({} is not a directory you can write to); set \
                     AGENT_SWARM_RUNTIME_DIR",
                    d.display(),
                    dir.display()
                ))
            };
        }
        p = dir.parent();
    }
    Err(format!("{} cannot be created", d.display()))
}

/// One machine: its control path, its connection (a local check, never a
/// login) and, over an open connection, its agent-swarm version.
pub(super) fn host_state(ssh: &Ssh, host: &Remote) -> (Level, String) {
    if let Err(e) = ssh.control_path(host) {
        return (Level::Warn, e.to_string());
    }
    match ssh.check(host) {
        Ok(Check::Open) => match install::remote_version(ssh, host, HOST_VERSION_TIMEOUT) {
            Ok(v) => match install::version_note(&v) {
                Some(n) => (Level::Info, format!("connected; {n}")),
                None => (Level::Ok, format!("connected; agent-swarm {v} there")),
            },
            Err(e) => (
                Level::Warn,
                format!("connected, but agent-swarm does not answer there: {e}"),
            ),
        },
        Ok(Check::Closed) => (
            Level::Info,
            format!("not connected (`agent-swarm host connect {}`)", host.name),
        ),
        Ok(Check::Stale) => (
            Level::Warn,
            format!(
                "a dead control socket ({}): its connection was killed; the next connect \
                 removes it",
                ssh.control_path(host)
                    .map(|p| p.display().to_string())
                    .unwrap_or_default()
            ),
        ),
        Err(e) => (Level::Warn, format!("checking the connection: {e}")),
    }
}

#[cfg(test)]
mod tests;
