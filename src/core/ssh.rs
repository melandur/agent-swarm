//! SSH driver for other machines (`[hosts.<name>]`), built like
//! [`crate::core::tmux`]: argument lists are built by small pure functions,
//! every call made without a person at a terminal runs under a hard
//! timeout (the child is killed on expiry, [`SshError::Timeout`]), and
//! calls are timed with `perf::record` (`ssh.call`, `ssh.timeout`,
//! `ssh.connect`).
//!
//! **One shared connection per machine** (OpenSSH connection sharing). Its
//! control socket is `<runtime>/ssh/<host name>.sock`: our own name, not
//! `%C`, so a stale file can be found and removed. Opening it may need a
//! key touch; everything after that reuses it, and it closes by itself
//! after `[ssh] idle_exit_s` without use.
//!
//! **Background work never authenticates.** [`Ssh::run`] always passes the
//! guard (`ControlMaster=no`, `ProxyCommand=false`, `BatchMode=yes`): with
//! no open connection ssh fails in a few ms instead of logging in, and the
//! call returns [`SshError::NotConnected`]. `-O check` and `-O exit` pass
//! it too (with `ControlMaster yes` or `ask` from the user's settings ssh
//! would log in for them instead of asking the socket). Only
//! [`Ssh::connect`] (and [`Ssh::run_foreground`] for a person at a
//! terminal) opens one.
//!
//! Facts this relies on (OpenSSH 10.6, `docs/multi-machine.md` section
//! 10): a connection is opened **without `-f`** (ssh backgrounds the
//! shared connection itself after authentication; with `-f`, a socket that
//! could not be created leaves an authenticated connection running that
//! nothing can find again); a connection killed hard leaves its socket file
//! (`-O check` then says "Connection refused") and the file must be removed
//! before a new one is opened; a second opener racing the first stays in
//! the foreground with "already exists, disabling multiplexing".

use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use crate::core::config::{Config, HostConfig, SshConfig};
use crate::core::{perf, util};

/// Longest control socket path, in bytes. A Unix socket address holds 107
/// bytes (plus the NUL), and ssh first binds `<path>.<16 random
/// characters>` and renames it: 107 - 17 = 90 (measured: 90 works, 91
/// fails with "too long for Unix domain socket").
pub const MAX_CONTROL_PATH: usize = 90;

/// Longest `-O check` / `-O exit` (a local socket round trip; a few ms).
const CHECK_TIMEOUT_MAX: Duration = Duration::from_secs(5);

/// How long a finished client may keep its output pipes open (a shared
/// connection that still holds them) before its output is taken as it is.
const PIPE_GRACE: Duration = Duration::from_millis(500);

/// Most output kept per stream of one call; more stops the call (the
/// child is killed, [`SshError::Protocol`]).
pub const MAX_OUTPUT: usize = 32 << 20;

/// How long [`Ssh::disconnect`] waits for the socket to go after `-O exit`
/// was answered (the connection shuts down after answering).
const DISCONNECT_WAIT: Duration = Duration::from_secs(2);

/// First on every command line whose stderr is read: ssh keeps the first
/// value of an option, so a `LogLevel QUIET` (or `FATAL`, `ERROR`) in the
/// user's ssh config cannot hide the texts matched here ("Connection
/// refused" of a stale socket; `ERROR` would hide the guard's line).
const LOG_LEVEL_OPTS: [&str; 2] = ["-o", "LogLevel=INFO"];

/// No `RemoteCommand` of the user's ssh config: with one, every command
/// line fails ("Cannot execute command-line and remote command").
const NO_REMOTE_COMMAND_OPTS: [&str; 2] = ["-o", "RemoteCommand=none"];

/// First on every call: none of the forwards of the user's ssh config on
/// agent-swarm's own connections. A `LocalForward` there would otherwise
/// be bound by the shared connection (and its port taken from the user's
/// own ssh), and with `ExitOnForwardFailure yes` a direct login fails while
/// another ssh holds the port. No agent and no X11 forwarding either
/// (`ClearAllForwardings` clears only port forwards): agent-swarm needs
/// neither, and with `ForwardAgent yes` the other machine could use this
/// machine's ssh-agent for as long as the shared connection is open (its
/// polls, every few seconds, would ask for it again and again).
const CLEAR_FORWARDS_OPTS: [&str; 6] = [
    "-o",
    "ClearAllForwardings=yes",
    "-o",
    "ForwardAgent=no",
    "-o",
    "ForwardX11=no",
];

/// The guard, on every call made over the shared connection (commands and
/// `-O check` / `-O exit`), before `[ssh] args` (ssh keeps the first value
/// of an option): never a connection of its own, and a login it would
/// start anyway ends at once instead of asking for anything.
const GUARD_OPTS: [&str; 6] = [
    "-o",
    "ControlMaster=no",
    "-o",
    "ProxyCommand=false",
    "-o",
    "BatchMode=yes",
];

/// On every call that asks for a terminal: no escape character, so a line
/// that starts with `~` typed into an attached session reaches it (with the
/// default, `~.` after Enter would end the attach).
const NO_ESCAPE_OPTS: [&str; 2] = ["-o", "EscapeChar=none"];

/// How long the opener that has the terminal gets to end after SIGTERM
/// before it is killed: ssh waiting at a password or passphrase prompt
/// turned echo off and turns it back on when it ends (SIGKILL would leave
/// the terminal without echo).
const TERM_GRACE: Duration = Duration::from_secs(1);

/// The lock held while an opener runs, by any agent-swarm of this user:
/// `<runtime>/connect.lock` (in the runtime dir itself, next to `ssh/`, so
/// that it is apart from every per-machine lock `ssh/<name>.lock` and the
/// socket dir holds only what belongs to a machine). Never two logins at
/// once, so two key-touch prompts are never pending together.
pub const LOGIN_LOCK: &str = "connect.lock";

/// How long the machine's own connect lock must have been busy before a
/// connect says that it waits ([`Ssh::with_wait_note`]): it is also held for
/// a moment by checks and by the removal of a stale socket, which are no
/// login. (Only an opener holds [`LOGIN_LOCK`]: that one is said at once.)
pub const WAIT_NOTE_AFTER: Duration = Duration::from_millis(300);

/// How often a wait that a cancel flag can end looks at the flag.
const CANCEL_POLL: Duration = Duration::from_millis(20);

/// Options on the shared connection: a dead peer is noticed within about
/// 45 s. They come after `[ssh] args`, so the user's own win (ssh takes
/// the first value of each option).
const CONNECTION_OPTS: [&str; 6] = [
    "-o",
    "ConnectTimeout=10",
    "-o",
    "ServerAliveInterval=15",
    "-o",
    "ServerAliveCountMax=3",
];

/// Most characters of ssh's or the other machine's text kept in an
/// [`SshError`] (see [`remote_text`]).
pub const MAX_ERROR_TEXT: usize = 2_000;

/// What ssh prints when the guard stopped a client that found no open
/// connection (`ProxyCommand=false` ended the would-be login at once).
const GUARD_STOPPED: &str = "Connection closed by UNKNOWN port 65535";

/// What a client of an open shared connection prints when the machine
/// refused the session it asked for (sshd's `MaxSessions` reached; then
/// the guard's line follows).
const SESSION_REFUSED: &str = "Session open refused by peer";

#[derive(Debug, thiserror::Error)]
pub enum SshError {
    #[error(
        "not connected to {0}; run `agent-swarm host connect {0}` (or this command at a terminal)"
    )]
    NotConnected(String),
    #[error("login to {host} failed (permission denied); run `ssh {dest}` to see why")]
    AuthFailed { host: String, dest: String },
    #[error(
        "the host key of {host} is not known or has changed; run `ssh {dest}` once to accept its host key"
    )]
    HostKey { host: String, dest: String },
    #[error("{host} is unreachable: {detail}")]
    Unreachable { host: String, detail: String },
    /// Another agent-swarm (another TUI, `host connect` in another
    /// terminal) had a login running until the connect's deadline.
    #[error(
        "gave up connecting to {host} after {ms} ms: another agent-swarm is waiting for a login to \
         finish (perhaps a key touch in another terminal); finish or cancel that one, then connect \
         again"
    )]
    OtherLogin { host: String, ms: u64 },
    /// The other machine's agent-swarm answered that the session asked
    /// about is not running there (`session output` of a stopped session).
    #[error("session '{session}' is not running on {host}")]
    NotRunning { host: String, session: String },
    /// The call was given up because its cancel flag was set (the TUI is
    /// quitting); its ssh child was ended.
    #[error("ssh to {host} was cancelled (agent-swarm is stopping)")]
    Cancelled { host: String },
    #[error("ssh {op} to {host} timed out after {ms} ms (killed)")]
    Timeout {
        host: String,
        op: &'static str,
        ms: u64,
    },
    #[error("ssh binary '{0}' not found; install OpenSSH or set [ssh] binary")]
    NotFound(String),
    #[error(
        "no agent-swarm at '{bin}' on {host} (exit 127); install it there or set [hosts.{host}] bin"
    )]
    RemoteMissing { host: String, bin: String },
    #[error("the agent-swarm on {host} is too old (it has no `api` command); update it")]
    RemoteTooOld { host: String },
    #[error(
        "{host} runs another agent-swarm version (snapshot format {proto}, this one reads {ours}); update one of them"
    )]
    OtherProto { host: String, proto: u64, ours: u32 },
    #[error("no usable answer from {host}: {detail}")]
    Protocol { host: String, detail: String },
    /// The connection is open, but the machine refused one more session on
    /// it (OpenSSH: "Session open refused by peer").
    #[error(
        "{host} refused another session on the shared connection: its ssh server allows only so \
         many at a time (MaxSessions, 10 unless changed there), and every attach through the \
         connection holds one; end an attach to {host} or raise MaxSessions in its sshd_config"
    )]
    SessionRefused { host: String },
    #[error("ssh to {host} failed (exit {code:?}): {stderr}")]
    Failed {
        host: String,
        code: Option<i32>,
        stderr: String,
    },
    /// The runtime directory or a control path cannot be used.
    #[error("{0}")]
    Runtime(String),
    /// The ssh program could not be started: no client ran, nothing was
    /// sent. (A client that ran and then could not be waited for is
    /// [`SshError::Failed`].)
    #[error("failed to run ssh: {0}")]
    Spawn(std::io::Error),
}

impl SshError {
    /// [`SshError::Failed`]; `stderr` (ssh's or the other machine's) is
    /// made safe to print with [`remote_text`].
    pub fn failed(host: &str, code: Option<i32>, stderr: &str) -> SshError {
        SshError::Failed {
            host: host.to_string(),
            code,
            stderr: remote_text(stderr),
        }
    }

    /// [`SshError::Protocol`]; `detail` is made safe with [`remote_text`].
    pub fn protocol(host: &str, detail: &str) -> SshError {
        SshError::Protocol {
            host: host.to_string(),
            detail: remote_text(detail),
        }
    }

    /// [`SshError::Unreachable`]; `detail` is made safe with
    /// [`remote_text`].
    pub fn unreachable(host: &str, detail: &str) -> SshError {
        SshError::Unreachable {
            host: host.to_string(),
            detail: remote_text(detail),
        }
    }
}

/// Text from ssh's output or from the other machine, as an [`SshError`]
/// keeps it: every control character except newline and tab is written out
/// (`\u{1b}`, `\r`), so a terminal that shows the error never acts on an
/// escape sequence from a remote rc file or a hostile machine, and it is
/// cut to [`MAX_ERROR_TEXT`] characters (then `…`).
pub fn remote_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len().min(MAX_ERROR_TEXT) + 3);
    let mut n = 0;
    for c in s.chars() {
        let safe = !c.is_control() || c == '\n' || c == '\t';
        let mut push = |c: char| {
            if n >= MAX_ERROR_TEXT {
                return false;
            }
            out.push(c);
            n += 1;
            true
        };
        let fits = if safe {
            push(c)
        } else {
            c.escape_default().all(&mut push)
        };
        if !fits {
            out.push('…');
            break;
        }
    }
    out
}

/// Raw result of one ssh invocation: the remote command's own output and
/// exit status (or ssh's, 255, when ssh itself failed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    pub stdout: String,
    pub stderr: String,
    pub code: Option<i32>,
}

impl Output {
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }
}

/// The error of [`Ssh::try_run`]: ssh's own failure, and whether the ssh
/// client was started at all. A call whose client never started sent
/// nothing; the same error (above all [`SshError::NotConnected`]) can also
/// come from a call that was sent, and then says nothing of whether the
/// command ran there.
#[derive(Debug)]
pub struct RunError {
    pub error: SshError,
    /// The ssh client was started (the command may have reached the
    /// other machine).
    pub started: bool,
}

/// One configured machine: its `[hosts.<name>]` name, SSH destination and
/// agent-swarm binary there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Remote {
    pub name: String,
    pub dest: String,
    pub bin: String,
}

impl Remote {
    pub fn new(name: &str, host: &HostConfig) -> Remote {
        Remote {
            name: name.to_string(),
            dest: host.destination(name).to_string(),
            bin: host.bin.clone(),
        }
    }

    /// `[hosts.<name>]` of `cfg`, if there is one.
    pub fn from_config(cfg: &Config, name: &str) -> Option<Remote> {
        cfg.hosts.get(name).map(|h| Remote::new(name, h))
    }
}

/// What `-O check` says about a machine's shared connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Check {
    /// Open (the answer counts as a use: the idle countdown restarts).
    Open,
    /// No socket file.
    Closed,
    /// A socket file nothing listens on (the connection was killed).
    Stale,
}

/// What [`Ssh::connect`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Connected {
    /// It was open already (perhaps opened by a concurrent connect).
    AlreadyOpen,
    /// This call opened it.
    Opened,
}

/// The ssh client of this machine, bound to `[ssh]` and the runtime dir.
#[derive(Debug, Clone)]
pub struct Ssh {
    binary: String,
    args: Vec<String>,
    runtime_dir: PathBuf,
    command_timeout: Duration,
    connect_timeout: Duration,
    idle_exit_s: u64,
    /// Set: every wait gives up when the flag is set
    /// ([`SshError::Cancelled`]), and children are started in a process
    /// group of their own (see [`Ssh::with_cancel`]).
    cancel: Option<Arc<AtomicBool>>,
    /// Called once per [`Ssh::connect`] that has to wait for another
    /// login (see [`Ssh::with_wait_note`]).
    wait_note: Option<fn(&Remote)>,
    /// Calls of the other machine's agent-swarm go over the channel (see
    /// [`Ssh::with_channel`]).
    channel: bool,
    /// `[ssh] channel`.
    channel_allowed: bool,
}

impl Ssh {
    /// The client for `cfg`, with its sockets under `runtime_dir/ssh`.
    pub fn new(cfg: &SshConfig, runtime_dir: &Path) -> Ssh {
        let binary = util::expand_tilde(cfg.binary.trim(), util::home_dir().as_deref());
        Ssh {
            binary: binary.to_string_lossy().into_owned(),
            args: cfg.args.clone(),
            runtime_dir: runtime_dir.to_path_buf(),
            command_timeout: Duration::from_millis(cfg.command_timeout_ms),
            connect_timeout: Duration::from_millis(cfg.connect_timeout_ms),
            idle_exit_s: cfg.idle_exit_s,
            cancel: None,
            wait_note: None,
            channel: false,
            channel_allowed: cfg.channel,
        }
    }

    /// This client with the channel, for a process that stays and calls
    /// again and again (the TUI and its machine watchers): [`Ssh::run`] and
    /// [`Ssh::try_run`] reach the other machine's agent-swarm through one
    /// long-lived `api serve` there (`crate::core::serve`), started over
    /// the open connection by the first call, instead of a new ssh session
    /// and login shell per call. Where there is no channel (an agent-swarm
    /// there without `api serve`, or it could not be opened) every call
    /// runs by itself as without this. Clients of one process share the
    /// channel of a machine; [`Ssh::close_channels`] ends them. With `[ssh]
    /// channel = false` this changes nothing.
    pub fn with_channel(mut self) -> Ssh {
        self.channel = self.channel_allowed;
        self
    }

    /// Whether this client reaches the other machines through the channel
    /// ([`Ssh::with_channel`] with `[ssh] channel` on).
    pub fn uses_channel(&self) -> bool {
        self.channel
    }

    /// End this process's channels to the machines of this runtime dir (a
    /// call waiting on one fails). They also end by themselves with this
    /// process, and with their connection.
    pub fn close_channels(&self) {
        stream::close_all(&self.socket_dir());
    }

    /// Whether this process has an open channel to `host`.
    pub fn channel_open(&self, host: &Remote) -> bool {
        self.control_path(host).is_ok_and(|cp| stream::is_open(&cp))
    }

    /// This client with a cancel flag, for the machine watchers (and the
    /// connects of `host connect`, whose flag a signal sets): once `flag`
    /// is set, every wait gives up within a few tens of ms with
    /// [`SshError::Cancelled`] (the wait for a connect lock, the moment
    /// before an opener starts, the wait for the opener and the wait for a
    /// call), and the child of a cancelled wait is ended (SIGTERM, then
    /// SIGKILL after a grace period). Its children (except an interactive
    /// opener, which needs the terminal) run in a process group of their
    /// own, which is signalled as a whole on cancel and on a timeout: a
    /// wrapper script given as `[ssh] binary` that runs ssh as a child does
    /// not leave it behind. Without a flag (the rest of the command line)
    /// children stay in the caller's process group, so that a Ctrl-C at the
    /// terminal reaches them.
    pub fn with_cancel(mut self, flag: Arc<AtomicBool>) -> Ssh {
        self.cancel = Some(flag);
        self
    }

    /// This client with `note`, called (at most once per [`Ssh::connect`])
    /// when a connect finds another login running and has to wait for it:
    /// the login lock is taken ([`LOGIN_LOCK`]), or the machine's own
    /// connect lock has been taken for a moment ([`WAIT_NOTE_AFTER`]). For a
    /// person at a terminal, who otherwise sees nothing until the connect
    /// returns; the machine watchers have none.
    pub fn with_wait_note(mut self, note: fn(&Remote)) -> Ssh {
        self.wait_note = Some(note);
        self
    }

    /// Whether the cancel flag is set.
    pub fn cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(|f| f.load(Ordering::SeqCst))
    }

    fn check_cancel(&self, host: &Remote) -> Result<(), SshError> {
        if self.cancelled() {
            Err(SshError::Cancelled {
                host: host.name.clone(),
            })
        } else {
            Ok(())
        }
    }

    /// Whether children run in a process group of their own (only with a
    /// cancel flag).
    fn own_group(&self) -> bool {
        self.cancel.is_some()
    }

    pub fn binary(&self) -> &str {
        &self.binary
    }

    pub fn command_timeout(&self) -> Duration {
        self.command_timeout
    }

    /// `<runtime>/ssh`.
    pub fn socket_dir(&self) -> PathBuf {
        self.runtime_dir.join("ssh")
    }

    /// The control socket of `host`: `<runtime>/ssh/<name>.sock`. An error
    /// when it is too long for a socket address.
    pub fn control_path(&self, host: &Remote) -> Result<PathBuf, SshError> {
        let p = self.socket_dir().join(format!("{}.sock", host.name));
        control_path_fits(&p)?;
        Ok(p)
    }

    /// The control path of `host` for a call that uses it (or the lock file
    /// next to it), with the runtime directory and its `ssh` directory
    /// checked as [`check_private_dir`] does, creating nothing: `None` when
    /// the `ssh` directory does not exist (no socket can be there; the
    /// runtime directory is then not looked at, as before a first
    /// connect). A directory that exists but is not this user's own and
    /// closed to everybody else is an error: whoever can write there could
    /// put a program of theirs behind the socket's name and be taken for
    /// the shared connection.
    fn usable_control_path(&self, host: &Remote) -> Result<Option<PathBuf>, SshError> {
        let cp = self.control_path(host)?;
        let sd = self.socket_dir();
        if std::fs::symlink_metadata(&sd).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
            return Ok(None);
        }
        let there = check_private_dir(&self.runtime_dir)? && check_private_dir(&sd)?;
        Ok(there.then_some(cp))
    }

    /// The control path, with the runtime directories created (0700) and
    /// checked: owned by this user, closed to everybody else.
    fn prepare(&self, host: &Remote) -> Result<PathBuf, SshError> {
        let p = self.control_path(host)?;
        ensure_private_dir(&self.runtime_dir)?;
        ensure_private_dir(&self.socket_dir())?;
        Ok(p)
    }

    fn check_timeout(&self) -> Duration {
        self.command_timeout.min(CHECK_TIMEOUT_MAX)
    }

    /// `ssh -O check|exit` arguments. The guard comes before `[ssh] args`
    /// here too: with `ControlMaster yes` or `ask` (in those arguments or
    /// in the user's ssh config) ssh does not use the control socket for a
    /// `-O` command but logs in by itself; `ControlMaster=no` first keeps
    /// it on the socket, and the rest of the guard stops a login anyway.
    pub fn control_args(&self, host: &Remote, cp: &Path, op: &str) -> Vec<String> {
        let mut a: Vec<String> = strings(&CLEAR_FORWARDS_OPTS);
        a.extend(strings(&LOG_LEVEL_OPTS));
        a.extend(["-o".to_string(), control_path_opt(cp)]);
        a.extend(strings(&GUARD_OPTS));
        a.extend(self.args.iter().cloned());
        a.extend(["-O".into(), op.into(), "--".into(), host.dest.clone()]);
        a
    }

    /// Arguments that open the shared connection (no `-f`, see the module
    /// docs). `interactive = false` adds `BatchMode=yes` (nothing may ask)
    /// and `LogLevel=INFO` (its stderr is read); interactively the person
    /// sees ssh's messages at their own level.
    pub fn connect_args(&self, host: &Remote, cp: &Path, interactive: bool) -> Vec<String> {
        let mut a: Vec<String> = strings(&CLEAR_FORWARDS_OPTS);
        if !interactive {
            a.extend(strings(&LOG_LEVEL_OPTS));
        }
        a.extend(strings(&NO_REMOTE_COMMAND_OPTS));
        a.extend::<[String; 6]>([
            "-o".into(),
            "ControlMaster=yes".into(),
            "-o".into(),
            format!("ControlPersist={}", self.idle_exit_s),
            "-o".into(),
            control_path_opt(cp),
        ]);
        if !interactive {
            a.extend(["-o".into(), "BatchMode=yes".into()]);
        }
        a.extend(self.args.iter().cloned());
        a.extend(CONNECTION_OPTS.iter().map(|s| s.to_string()));
        a.extend(["-N".into(), "--".into(), host.dest.clone()]);
        a
    }

    /// Arguments of a client that runs `line` over the open connection and
    /// never logs in by itself (the guard comes first: ssh takes the first
    /// value of each option, and `[ssh] args` holds no flag that sets one
    /// directly, so they cannot undo it). For a call whose stderr is read.
    pub fn guarded_args(&self, host: &Remote, cp: &Path, line: &str, tty: bool) -> Vec<String> {
        self.guarded_args_with(host, cp, line, tty, true)
    }

    /// [`Ssh::guarded_args`] without `LogLevel`: for a person at a terminal
    /// (nothing reads its stderr; their own level applies).
    fn guarded_args_quiet(&self, host: &Remote, cp: &Path, line: &str, tty: bool) -> Vec<String> {
        self.guarded_args_with(host, cp, line, tty, false)
    }

    fn guarded_args_with(
        &self,
        host: &Remote,
        cp: &Path,
        line: &str,
        tty: bool,
        log_level: bool,
    ) -> Vec<String> {
        let mut a = strings(&CLEAR_FORWARDS_OPTS);
        if log_level {
            a.extend(strings(&LOG_LEVEL_OPTS));
        }
        a.extend(strings(&NO_REMOTE_COMMAND_OPTS));
        a.extend(["-o".to_string(), control_path_opt(cp)]);
        a.extend(strings(&GUARD_OPTS));
        if tty {
            a.extend(strings(&NO_ESCAPE_OPTS));
        }
        a.extend(self.args.iter().cloned());
        a.push(if tty { "-tt" } else { "-T" }.into());
        a.extend(["--".into(), host.dest.clone(), line.to_string()]);
        a
    }

    /// Arguments of a one-off direct login for a person at a terminal (no
    /// connection sharing at all).
    pub fn direct_args(&self, host: &Remote, line: &str, tty: bool) -> Vec<String> {
        let mut a = strings(&CLEAR_FORWARDS_OPTS);
        a.extend(strings(&NO_REMOTE_COMMAND_OPTS));
        a.extend::<[String; 4]>([
            "-o".into(),
            "ControlMaster=no".into(),
            "-o".into(),
            "ControlPath=none".into(),
        ]);
        if tty {
            a.extend(strings(&NO_ESCAPE_OPTS));
        }
        a.extend(self.args.iter().cloned());
        a.extend(CONNECTION_OPTS.iter().map(|s| s.to_string()));
        a.push(if tty { "-tt" } else { "-T" }.into());
        a.extend(["--".into(), host.dest.clone(), line.to_string()]);
        a
    }

    /// A direct login that may ask nothing (`BatchMode=yes`, no connection
    /// sharing), running `true` there, under `[ssh] connect_timeout_ms`:
    /// `host setup` asks whether a key lets this user in, and whether the
    /// host key is known, before anything is saved. The output is ssh's
    /// (255 and its stderr when the login failed, see [`classify`]). The
    /// host key must be known already (`StrictHostKeyChecking=ask`, which
    /// never asks here): an `accept-new` or `no` in the user's ssh config
    /// would take an unknown key without anybody seeing its fingerprint,
    /// and `no` would even log in past a changed one.
    pub fn probe_login(&self, host: &Remote) -> Result<Output, SshError> {
        let mut a = strings(&LOG_LEVEL_OPTS);
        a.extend(strings(&[
            "-o",
            "BatchMode=yes",
            "-o",
            "StrictHostKeyChecking=ask",
        ]));
        a.extend(self.direct_args(host, "true", false));
        self.exec(host, "probe", &a, None, self.connect_timeout)
    }

    /// `-O check`, under a short timeout. No socket file: `Closed` without
    /// running ssh; a socket dir that is not private: an error, also
    /// without running ssh ([`Ssh::usable_control_path`]). A check ended
    /// by a signal is run once more: a Ctrl-C at the terminal reaches the
    /// whole foreground process group, this short-lived child included,
    /// and says nothing about the connection.
    pub fn check(&self, host: &Remote) -> Result<Check, SshError> {
        let Some(cp) = self.usable_control_path(host)? else {
            return Ok(Check::Closed);
        };
        if std::fs::symlink_metadata(&cp).is_err() {
            return Ok(Check::Closed);
        }
        let args = self.control_args(host, &cp, "check");
        let mut out = self.exec(host, "check", &args, None, self.check_timeout())?;
        if out.code.is_none() {
            log::debug!(
                "ssh: the check of {} was ended by a signal; again",
                host.name
            );
            out = self.exec(host, "check", &args, None, self.check_timeout())?;
        }
        if out.success() {
            return Ok(Check::Open);
        }
        // (a channel of this process over a connection that is gone has
        // ended, or would never answer: its calls fail now)
        stream::close(&cp);
        let e = out.stderr.as_str();
        if e.contains("Connection refused") {
            Ok(Check::Stale)
        } else if e.contains("No such file or directory") || std::fs::symlink_metadata(&cp).is_err()
        {
            Ok(Check::Closed)
        } else {
            Err(failed(host, &out))
        }
    }

    /// Whether `host`'s shared connection is open (any error: no). Only for
    /// a display; anything that acts on the answer uses [`Ssh::check`], so
    /// that an error is not taken for a closed connection.
    pub fn connected(&self, host: &Remote) -> bool {
        matches!(self.check(host), Ok(Check::Open))
    }

    /// The pid of `host`'s shared connection (`-O check` reports it).
    pub fn master_pid(&self, host: &Remote) -> Option<u32> {
        let cp = self.usable_control_path(host).ok()??;
        let out = self
            .exec(
                host,
                "check",
                &self.control_args(host, &cp, "check"),
                None,
                self.check_timeout(),
            )
            .ok()?;
        out.success()
            .then(|| parse_master_pid(&out.stderr))
            .flatten()
    }

    /// Open `host`'s shared connection unless it is open. A stale socket
    /// file is removed first (only when the check said nothing listens,
    /// and only under the lock, so a socket another connect has just
    /// opened is never removed); a check that timed out is an error. Two
    /// connects of one machine, in this process or another, never both
    /// open one: a lock file in the socket dir serializes them, and an
    /// opener that finds the socket taken anyway is stopped and the open
    /// connection used.
    ///
    /// `interactive = false` (no person at a terminal): `BatchMode=yes`,
    /// stdin closed, stderr into a file; `interactive = true`: the terminal
    /// is inherited so prompts work. Both are killed after `[ssh]
    /// connect_timeout_ms` (a key touch may be pending until then).
    ///
    /// Only one opener runs at a time for all agent-swarm processes of this
    /// user ([`LOGIN_LOCK`]: two key-touch prompts at once could not be told
    /// apart): a connect waits for another one's login up to its own
    /// deadline, then fails with [`SshError::OtherLogin`]. The login lock is
    /// held only while the opener runs (not over the checks after it).
    ///
    /// The deadline (`connect_timeout_ms` from the start) covers the waits
    /// for the machine's lock and for the login lock and the checks between
    /// them. The opener then gets a time limit of its own, the whole
    /// `connect_timeout_ms` from the moment it starts, so that a connect that
    /// waited long for another login does not start one that cannot finish
    /// in time; when the deadline has passed by the time the login lock is
    /// taken, no opener is started ([`SshError::OtherLogin`]). A call can so
    /// take about twice `connect_timeout_ms`, plus the checks after the
    /// opener.
    pub fn connect(&self, host: &Remote, interactive: bool) -> Result<Connected, SshError> {
        let start = Instant::now();
        let cp = self.prepare(host)?;
        self.check_cancel(host)?;
        if self.check(host)? == Check::Open {
            return Ok(Connected::AlreadyOpen);
        }
        let deadline = start + self.connect_timeout;
        // Said once, whichever lock turns out to be busy.
        let mut noted = false;
        let mut note = || {
            if !noted {
                noted = true;
                if let Some(f) = self.wait_note {
                    f(host);
                }
            }
        };
        let _lock = self.lock(host, deadline, WAIT_NOTE_AFTER, &mut note)?;
        // Another connect may have opened it while this one waited.
        if self.settle(host, &cp)? == Check::Open {
            return Ok(Connected::AlreadyOpen);
        }
        // One login at a time across every agent-swarm of this user (always
        // after the machine's own lock, so every process locks in the same
        // order).
        let login = self.login_lock(host, deadline, &mut note)?;
        self.check_cancel(host)?;
        if Instant::now() >= deadline {
            // Taken only after the deadline (the checks or the waits used
            // it up): a login started now would be killed at once, after
            // the key had asked for a touch.
            log::warn!(
                "ssh: connecting to {}: the deadline passed before the login could start",
                host.name
            );
            return Err(SshError::OtherLogin {
                host: host.name.clone(),
                ms: ms(self.connect_timeout),
            });
        }
        // The opener's own time limit, counted from now: a login does not
        // get less time because this connect waited for another one.
        let open_deadline = Instant::now() + self.connect_timeout;
        let r = self.open(host, &cp, interactive, open_deadline, login);
        perf::record("ssh.connect", start.elapsed());
        match &r {
            Ok(_) => log::info!("ssh: connected to {}", host.name),
            // (Given up on purpose: no failure.)
            Err(e @ SshError::Cancelled { .. }) => log::debug!("ssh: connecting: {e}"),
            Err(e) => log::warn!("ssh: connecting to {} failed: {e}", host.name),
        }
        r
    }

    /// Check, and remove a stale socket file (call with the lock held).
    /// Returns `Open` or `Closed`.
    fn settle(&self, host: &Remote, cp: &Path) -> Result<Check, SshError> {
        match self.check(host)? {
            Check::Stale => {
                log::info!("ssh: removing the stale control socket {}", cp.display());
                remove_if_exists(cp)?;
                Ok(Check::Closed)
            }
            c => Ok(c),
        }
    }

    /// Run the opener until it returns (then the connection must answer a
    /// check) or `deadline` passes (then it is killed). `login` (the login
    /// lock) is let go as soon as the opener has ended.
    fn open(
        &self,
        host: &Remote,
        cp: &Path,
        interactive: bool,
        deadline: Instant,
        login: ConnectLock,
    ) -> Result<Connected, SshError> {
        let err_file = self.socket_dir().join(format!("{}.err", host.name));
        let r = self.open_with(host, cp, interactive, deadline, &err_file, login);
        if !interactive {
            let _ = std::fs::remove_file(&err_file);
        }
        r
    }

    fn open_with(
        &self,
        host: &Remote,
        cp: &Path,
        interactive: bool,
        deadline: Instant,
        err_file: &Path,
        login: ConnectLock,
    ) -> Result<Connected, SshError> {
        let ms = ms(self.connect_timeout);
        let mut cmd = Command::new(&self.binary);
        cmd.args(self.connect_args(host, cp, interactive));
        if !interactive {
            // Created new (an old one removed first): whatever is planted
            // at that name, a link is never followed.
            remove_if_exists(err_file)?;
            let f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(err_file)
                .map_err(|e| SshError::Runtime(format!("creating {}: {e}", err_file.display())))?;
            cmd.stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::from(f));
        }
        // (The interactive opener stays in the terminal's process group: it
        // may have to read a prompt's answer from it.)
        let group = self.own_group() && !interactive;
        let mut child = self.spawn(&mut cmd, group)?;
        let end = |child: &mut Child| {
            if group {
                kill_group(child);
            } else {
                kill(child);
            }
        };
        let read_err = || {
            if interactive {
                String::new()
            } else {
                std::fs::read_to_string(err_file)
                    .unwrap_or_default()
                    .trim()
                    .to_string()
            }
        };
        let status = loop {
            match child.try_wait() {
                Ok(Some(s)) => break s,
                Ok(None) => {}
                Err(e) => {
                    end(&mut child);
                    return Err(wait_failed(host, &e));
                }
            }
            if self.cancelled() {
                if group {
                    terminate_group(&mut child);
                } else {
                    terminate(&mut child);
                }
                return Err(SshError::Cancelled {
                    host: host.name.clone(),
                });
            }
            // Lost a race to another opener after logging in: it stays in
            // the foreground; stop it and use the other one's connection.
            // (The connect lock keeps two connects of this program apart;
            // this catches an opener outside it, e.g. a plain `ssh -M` of
            // the person's. Only seen here, where stderr is a file.)
            if read_err().contains("disabling multiplexing") {
                // No login of this one is going on any more (it ended in
                // the other connection's socket).
                drop(login);
                end(&mut child);
                return match self.check(host)? {
                    Check::Open => Ok(Connected::AlreadyOpen),
                    _ => Err(SshError::failed(
                        &host.name,
                        None,
                        "another connection took the control socket, which is gone again",
                    )),
                };
            }
            if Instant::now() >= deadline {
                if interactive {
                    // It has the terminal (perhaps at a prompt, echo off).
                    terminate(&mut child);
                } else {
                    end(&mut child);
                }
                perf::record("ssh.timeout", Duration::from_millis(ms));
                return Err(SshError::Timeout {
                    host: host.name.clone(),
                    op: "connect",
                    ms,
                });
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        // The opener has ended: what follows (checks, perhaps an `-O exit`)
        // cannot start a login, so other processes need not wait for it.
        drop(login);
        let stderr = read_err();
        if !status.success() {
            let out = Output {
                stdout: String::new(),
                stderr,
                code: status.code(),
            };
            // (The opener has no guard: "not connected" would be a failed
            // proxy command of the user's own config.)
            return Err(match classify(host, &out) {
                None | Some(SshError::NotConnected(_)) => failed(host, &out),
                Some(e) => e,
            });
        }
        match self.check(host) {
            Ok(Check::Open) => Ok(Connected::Opened),
            Ok(_) => Err(SshError::failed(
                &host.name,
                status.code(),
                if stderr.is_empty() {
                    "ssh exited without leaving a shared connection"
                } else {
                    &stderr
                },
            )),
            Err(e) => {
                // The opener succeeded, so a connection is probably open,
                // but it does not answer (the check failed or timed out):
                // not left behind for nobody to close.
                log::warn!(
                    "ssh: the new connection to {} does not answer ({e}); closing it",
                    host.name
                );
                let _ = self.exec(
                    host,
                    "exit",
                    &self.control_args(host, cp, "exit"),
                    None,
                    self.check_timeout(),
                );
                Err(e)
            }
        }
    }

    /// Close `host`'s shared connection now (`-O exit`) and wait (up to
    /// about 2 s) until its socket is gone, so a connect right after this
    /// never meets a dying connection. A socket still there then, like a
    /// stale socket file, is removed (unless a connect holds the lock: it
    /// removes the file itself). Only the socket file that was there
    /// before `-O exit` counts, held open meanwhile so that it stays the
    /// same file however it is written to: another file at the path is a
    /// connection somebody opened after this one went, left open, and this
    /// one is closed. A socket file already gone when it is looked at is a
    /// connection that ended by itself after the check: closed, and no
    /// `-O exit` is sent (it could only reach a newcomer's socket). A
    /// newcomer whose socket appears at the path at any time after the
    /// check and before ssh connects to the path for `-O exit` (before
    /// the look, so that its file is the one held, or after it) is still
    /// closed by the exit, and the answer is "was connected": only the
    /// machine's lock around check, exit and wait would rule that out
    /// (connects make sockets only under it), and a disconnect does not
    /// take it. Returns whether a connection was open (and is now closed).
    pub fn disconnect(&self, host: &Remote) -> Result<bool, SshError> {
        let Some(cp) = self.usable_control_path(host)? else {
            return Ok(false);
        };
        match self.check(host)? {
            Check::Closed => Ok(false),
            Check::Stale => {
                if let Ok(_lock) = self.lock(host, Instant::now(), Duration::MAX, &mut || {}) {
                    self.settle(host, &cp)?;
                }
                Ok(false)
            }
            Check::Open => {
                // (this process's channel over it goes first: its calls
                // fail as "not connected", not as a channel that broke)
                stream::close(&cp);
                // The socket file being closed. A connect (it holds the
                // machine's lock, a disconnect does not) may put a new
                // socket at the same path as soon as this one is gone:
                // that is somebody's new connection, not this one still
                // open, so only this file is waited for.
                let Some(closing) = HeldFile::open(&cp)? else {
                    log::info!("ssh: the connection to {} ended by itself", host.name);
                    return Ok(true);
                };
                let still_there = || closing.is_at(&cp);
                let out = self.exec(
                    host,
                    "exit",
                    &self.control_args(host, &cp, "exit"),
                    None,
                    self.check_timeout(),
                )?;
                if !out.success() && still_there() {
                    return Err(failed(host, &out));
                }
                let until = Instant::now() + DISCONNECT_WAIT;
                while still_there() && Instant::now() < until {
                    self.check_cancel(host)?;
                    std::thread::sleep(Duration::from_millis(20));
                }
                if still_there() {
                    if let Ok(_lock) = self.lock(host, Instant::now(), Duration::MAX, &mut || {}) {
                        if self.settle(host, &cp)? == Check::Open && still_there() {
                            return Err(SshError::failed(
                                &host.name,
                                out.code,
                                &format!(
                                    "the connection is still open {} s after `-O exit`",
                                    DISCONNECT_WAIT.as_secs()
                                ),
                            ));
                        }
                    }
                }
                log::info!("ssh: disconnected from {}", host.name);
                Ok(true)
            }
        }
    }

    /// Remove `host`'s socket file if nothing listens on it, without
    /// waiting: under the machine's connect lock, taken only when it is
    /// free (a connect that holds it removes a stale file itself), and only
    /// when a check under the lock still says stale. Returns what the
    /// socket is then: `Closed` (removed, or gone), `Open` (a connection has
    /// appeared) or `Stale` (the lock is busy; left as it is).
    pub fn remove_stale(&self, host: &Remote) -> Result<Check, SshError> {
        let Some(cp) = self.usable_control_path(host)? else {
            return Ok(Check::Closed);
        };
        if std::fs::symlink_metadata(&cp).is_err() {
            return Ok(Check::Closed);
        }
        let path = self.lock_path(host);
        let _lock = match acquire_lock(&path, Instant::now()) {
            Ok(l) => l,
            Err(LockError::Timeout | LockError::Cancelled) => return Ok(Check::Stale),
            Err(LockError::Io(e)) => {
                return Err(SshError::Runtime(format!("lock {}: {e}", path.display())));
            }
        };
        self.settle(host, &cp)
    }

    /// A background call: `host`'s agent-swarm with `args`, over the open
    /// connection only, under `timeout` (default `[ssh]
    /// command_timeout_ms`). The remote command's exit status is in the
    /// output; an error is ssh's own failure ([`SshError::NotConnected`]
    /// when no connection is open).
    pub fn run(
        &self,
        host: &Remote,
        args: &[String],
        stdin: Option<&[u8]>,
        timeout: Option<Duration>,
    ) -> Result<Output, SshError> {
        self.try_run(host, args, stdin, timeout)
            .map_err(|e| e.error)
    }

    /// [`Ssh::run`] for a whole remote shell command line.
    pub fn run_line(
        &self,
        host: &Remote,
        line: &str,
        stdin: Option<&[u8]>,
        timeout: Option<Duration>,
    ) -> Result<Output, SshError> {
        self.try_run_line(host, line, stdin, timeout)
            .map_err(|e| e.error)
    }

    /// [`Ssh::run`], with the error saying whether the ssh client was
    /// started at all (a call that changes something there needs to know
    /// whether anything was sent).
    pub fn try_run(
        &self,
        host: &Remote,
        args: &[String],
        stdin: Option<&[u8]>,
        timeout: Option<Duration>,
    ) -> Result<Output, RunError> {
        let mut timeout = timeout;
        if self.channel {
            let unsent = |error| RunError {
                error,
                started: false,
            };
            let cp = match self.usable_control_path(host).map_err(unsent)? {
                Some(cp) if std::fs::symlink_metadata(&cp).is_ok() => cp,
                _ => return Err(unsent(SshError::NotConnected(host.name.clone()))),
            };
            let limit = timeout.unwrap_or(self.command_timeout);
            let start = Instant::now();
            match stream::call(self, host, &cp, args, stdin, limit) {
                stream::Outcome::Done(out) => return Ok(out),
                stream::Outcome::Failed(e) => return Err(e),
                stream::Outcome::Unavailable => {
                    // Nothing ran there. What is left of the time limit
                    // (opening a channel may have taken some of it) is for
                    // the call by itself.
                    let left = limit.saturating_sub(start.elapsed());
                    if left.is_zero() {
                        perf::record("ssh.timeout", start.elapsed());
                        return Err(unsent(SshError::Timeout {
                            host: host.name.clone(),
                            op: "run",
                            ms: ms(limit),
                        }));
                    }
                    timeout = Some(left);
                }
            }
        }
        self.try_run_line(host, &remote_command(&host.bin, args), stdin, timeout)
    }

    /// [`Ssh::try_run`] for a whole remote shell command line.
    pub fn try_run_line(
        &self,
        host: &Remote,
        line: &str,
        stdin: Option<&[u8]>,
        timeout: Option<Duration>,
    ) -> Result<Output, RunError> {
        let unsent = |error| RunError {
            error,
            started: false,
        };
        let cp = match self.usable_control_path(host).map_err(unsent)? {
            Some(cp) if std::fs::symlink_metadata(&cp).is_ok() => cp,
            _ => return Err(unsent(SshError::NotConnected(host.name.clone()))),
        };
        let args = self.guarded_args(host, &cp, line, false);
        let out = self
            .exec(
                host,
                "run",
                &args,
                stdin,
                timeout.unwrap_or(self.command_timeout),
            )
            .map_err(|error| RunError {
                // `exec` gives these only when the client never started
                // (`spawn_error`); any other error of it may come after the
                // start (`Cancelled` also before it: counted as started,
                // which is the safe side)
                started: !matches!(error, SshError::NotFound(_) | SshError::Spawn(_)),
                error,
            })?;
        self.after_run(host, out).map_err(|error| RunError {
            error,
            started: true,
        })
    }

    /// The output of a guarded call that ran, or the error its exit 255
    /// stands for.
    fn after_run(&self, host: &Remote, out: Output) -> Result<Output, SshError> {
        if out.code == Some(255) {
            match classify(host, &out) {
                // The guard's line also ends a client whose session the
                // open connection could not give (refused by the machine):
                // only without an open connection is it "not connected".
                Some(SshError::NotConnected(_)) => {
                    return Err(match self.check(host) {
                        Ok(Check::Open) => failed(host, &out),
                        _ => SshError::NotConnected(host.name.clone()),
                    });
                }
                Some(e) => return Err(e),
                None => {}
            }
            // Not by its text (a quiet ssh prints none): the guard may have
            // stopped the client. Only with an open connection is it the
            // remote command's own 255.
            if !matches!(self.check(host), Ok(Check::Open)) {
                return Err(SshError::NotConnected(host.name.clone()));
            }
        }
        Ok(out)
    }

    /// For a person at a terminal (`-H` commands, attach): `host`'s
    /// agent-swarm with `args`, stdio inherited, no timeout. Uses the open
    /// connection; without one it logs in directly for this one command
    /// when stdin and stderr are terminals (the person sees any prompt; also
    /// when the control path cannot be used, so no connection can exist),
    /// otherwise [`SshError::NotConnected`] (or why the control path cannot
    /// be used).
    pub fn run_foreground(
        &self,
        host: &Remote,
        args: &[String],
        tty: bool,
    ) -> Result<ExitStatus, SshError> {
        let line = remote_command(&host.bin, args);
        let mut cmd = self.foreground_command(host, &line, tty)?;
        cmd.status().map_err(|e| spawn_error(&self.binary, e))
    }

    /// The command [`Ssh::run_foreground`] runs for a shell command line
    /// (stdio not set: inherited unless the caller changes it).
    pub fn foreground_command(
        &self,
        host: &Remote,
        line: &str,
        tty: bool,
    ) -> Result<Command, SshError> {
        use std::io::IsTerminal;
        let mut cmd = Command::new(&self.binary);
        let at_terminal = || std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
        // A control path ssh cannot use (too long, or a character it would
        // misread) was never used: no shared connection can exist, so at a
        // terminal the direct login (which needs no socket) is right;
        // without one the reason is the error.
        let cp = match self.control_path(host) {
            Ok(cp) => cp,
            Err(e) if at_terminal() => {
                log::info!("ssh: no connection to {} can exist ({e})", host.name);
                cmd.args(self.direct_args(host, line, tty));
                return Ok(cmd);
            }
            Err(e) => return Err(e),
        };
        // Any other error of the check is returned as it is: not "not
        // connected", and never a second, direct login next to an open
        // connection whose check timed out. (A socket dir that is not
        // private is such an error: the person is told, not logged in
        // directly past it.)
        if self.check(host)? == Check::Open {
            cmd.args(self.guarded_args_quiet(host, &cp, line, tty));
        } else if at_terminal() {
            cmd.args(self.direct_args(host, line, tty));
        } else {
            return Err(SshError::NotConnected(host.name.clone()));
        }
        Ok(cmd)
    }

    /// The client that runs `line` with a terminal over `host`'s open
    /// connection (the TUI's attach there; its stderr is read, so with
    /// `LogLevel`). The directories are checked like for every other use
    /// of the socket ([`Ssh::usable_control_path`]): the person types into
    /// whatever answers there. Only file checks, nothing runs: no `ssh`
    /// directory is [`SshError::NotConnected`]; without a connection the
    /// guard ends the client at once.
    pub fn attach_command(&self, host: &Remote, line: &str) -> Result<Command, SshError> {
        let Some(cp) = self.usable_control_path(host)? else {
            return Err(SshError::NotConnected(host.name.clone()));
        };
        let mut cmd = Command::new(&self.binary);
        cmd.args(self.guarded_args(host, &cp, line, true));
        Ok(cmd)
    }

    /// Start `cmd`; with `group`, in a process group of its own.
    fn spawn(&self, cmd: &mut Command, group: bool) -> Result<Child, SshError> {
        if group {
            cmd.process_group(0);
        }
        cmd.spawn().map_err(|e| spawn_error(&self.binary, e))
    }

    /// Run ssh with `args` and piped output under `timeout` (killed on
    /// expiry).
    fn exec(
        &self,
        host: &Remote,
        op: &'static str,
        args: &[String],
        stdin: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<Output, SshError> {
        let start = Instant::now();
        self.check_cancel(host)?;
        let group = self.own_group();
        let end = |child: &mut Child| {
            if group {
                kill_group(child);
            } else {
                kill(child);
            }
        };
        let mut cmd = Command::new(&self.binary);
        cmd.args(args)
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = self.spawn(&mut cmd, group)?;
        if let (Some(data), Some(mut pipe)) = (stdin, child.stdin.take()) {
            let data = data.to_vec();
            std::thread::spawn(move || {
                let _ = pipe.write_all(&data);
            });
        }
        // Output is collected as it arrives, so a client that exits while
        // something else still holds its pipes keeps what it printed.
        let (tx, rx) = mpsc::channel::<()>();
        let stdout = Arc::new(Mutex::new(Vec::new()));
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let stdout_full = Arc::new(AtomicBool::new(false));
        let stderr_full = Arc::new(AtomicBool::new(false));
        let mut open_pipes = 0;
        if let Some(pipe) = child.stdout.take() {
            collect(pipe, stdout.clone(), tx.clone(), stdout_full.clone());
            open_pipes += 1;
        }
        if let Some(pipe) = child.stderr.take() {
            collect(pipe, stderr.clone(), tx.clone(), stderr_full.clone());
            open_pipes += 1;
        }
        drop(tx);
        let deadline = start + timeout;
        let timeout_ms = ms(timeout);
        let mut status: Option<ExitStatus> = None;
        let mut exited_at: Option<Instant> = None;
        loop {
            let full = [(&stdout_full, "stdout"), (&stderr_full, "stderr")]
                .into_iter()
                .find(|(f, _)| f.load(Ordering::SeqCst))
                .map(|(_, name)| name);
            if let Some(stream) = full {
                end(&mut child);
                // (Debug: the error says it to the caller, and a machine
                // that keeps answering like this would repeat it on every
                // poll.)
                log::debug!(
                    "ssh {op} to {}: more than {} MiB on {stream}; killed",
                    host.name,
                    MAX_OUTPUT >> 20
                );
                return Err(SshError::protocol(
                    &host.name,
                    &format!(
                        "more than {} MiB of output on {stream}; the call was stopped",
                        MAX_OUTPUT >> 20
                    ),
                ));
            }
            if status.is_none() {
                match child.try_wait() {
                    Ok(Some(s)) => {
                        status = Some(s);
                        exited_at = Some(Instant::now());
                    }
                    Ok(None) => {}
                    Err(e) => {
                        end(&mut child);
                        return Err(wait_failed(host, &e));
                    }
                }
            }
            if self.cancelled() {
                // (A client that has exited was collected: nothing of it is
                // signalled any more. A child of a wrapper script that still
                // holds the pipes then lives on until it ends by itself:
                // accepted, because signalling the group of a collected
                // leader could hit a foreign group once its id is reused,
                // this window is only the short wait for the pipes while
                // quitting, and a call that ends normally leaves such a
                // child the same way.)
                if status.is_none() {
                    terminate_group(&mut child);
                }
                log::debug!("ssh {op} to {}: cancelled", host.name);
                return Err(SshError::Cancelled {
                    host: host.name.clone(),
                });
            }
            if status.is_some()
                && (open_pipes == 0 || exited_at.is_some_and(|t| t.elapsed() >= PIPE_GRACE))
            {
                break;
            }
            let now = Instant::now();
            if now >= deadline {
                if status.is_some() {
                    // It finished; something else still holds a pipe (the
                    // grace has not run out yet): its output is complete.
                    break;
                }
                end(&mut child);
                perf::record("ssh.timeout", start.elapsed());
                // (Debug: the error says it to the caller, and a machine
                // that does not answer would repeat it on every poll.)
                log::debug!(
                    "ssh {op} to {} timed out after {timeout_ms} ms; killed",
                    host.name
                );
                return Err(SshError::Timeout {
                    host: host.name.clone(),
                    op,
                    ms: timeout_ms,
                });
            }
            // Wake when a pipe closes, or soon to look at the process again.
            let slice = if open_pipes == 0 {
                Duration::from_micros(200)
            } else {
                CANCEL_POLL
            };
            match rx.recv_timeout(slice.min(deadline - now)) {
                Ok(()) => open_pipes -= 1,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    open_pipes = 0;
                    std::thread::sleep(Duration::from_micros(200));
                }
            }
        }
        perf::record("ssh.call", start.elapsed());
        let take = |b: &Arc<Mutex<Vec<u8>>>| {
            let buf = b.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            String::from_utf8_lossy(&buf).into_owned()
        };
        let out = Output {
            stdout: take(&stdout),
            stderr: take(&stderr).trim().to_string(),
            code: status.and_then(|s| s.code()),
        };
        log::debug!("ssh {op} {} -> {:?}", host.name, out.code);
        Ok(out)
    }

    /// The lock that keeps two connects of `host` from opening two
    /// connections: an exclusive `flock` on `<runtime>/ssh/<name>.lock`
    /// (see [`acquire_lock`]). Waits until `deadline`; `busy` is called once
    /// when it is still taken after `note_after`.
    fn lock(
        &self,
        host: &Remote,
        deadline: Instant,
        note_after: Duration,
        busy: &mut dyn FnMut(),
    ) -> Result<ConnectLock, SshError> {
        let path = self.lock_path(host);
        let cancel = self.cancel.as_deref();
        acquire_lock_noting(&path, deadline, cancel, note_after, busy).map_err(|e| match e {
            LockError::Timeout => SshError::Timeout {
                host: host.name.clone(),
                op: "connect (waiting for another connect)",
                ms: ms(self.connect_timeout),
            },
            LockError::Cancelled => SshError::Cancelled {
                host: host.name.clone(),
            },
            LockError::Io(e) => SshError::Runtime(format!("lock {}: {e}", path.display())),
        })
    }

    /// `<runtime>/ssh/<name>.lock`.
    fn lock_path(&self, host: &Remote) -> PathBuf {
        self.socket_dir().join(format!("{}.lock", host.name))
    }

    /// The lock held while an opener runs ([`LOGIN_LOCK`]), by whichever
    /// agent-swarm process: waits until `deadline` (then
    /// [`SshError::OtherLogin`]) or a cancel. `busy` is called when the
    /// first try finds it taken (another login is running).
    fn login_lock(
        &self,
        host: &Remote,
        deadline: Instant,
        busy: &mut dyn FnMut(),
    ) -> Result<ConnectLock, SshError> {
        let path = self.runtime_dir.join(LOGIN_LOCK);
        let cancel = self.cancel.as_deref();
        acquire_lock_noting(&path, deadline, cancel, Duration::ZERO, busy).map_err(|e| match e {
            LockError::Timeout => {
                log::warn!(
                    "ssh: connecting to {}: another agent-swarm had a login running until the deadline",
                    host.name
                );
                SshError::OtherLogin {
                    host: host.name.clone(),
                    ms: ms(self.connect_timeout),
                }
            }
            LockError::Cancelled => SshError::Cancelled {
                host: host.name.clone(),
            },
            LockError::Io(e) => SshError::Runtime(format!("lock {}: {e}", path.display())),
        })
    }
}

/// `ControlPath=<p>`.
fn control_path_opt(cp: &Path) -> String {
    format!("ControlPath={}", cp.display())
}

fn ms(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// Read `pipe` to its end into `buf` (as it arrives); report the end on
/// `done`. More than [`MAX_OUTPUT`] bytes: `full` is set and reading stops.
fn collect(
    mut pipe: impl Read + Send + 'static,
    buf: Arc<Mutex<Vec<u8>>>,
    done: mpsc::Sender<()>,
    full: Arc<AtomicBool>,
) {
    std::thread::spawn(move || {
        let mut chunk = [0u8; 8192];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    let mut b = buf
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if b.len() + n > MAX_OUTPUT {
                        full.store(true, Ordering::SeqCst);
                        break;
                    }
                    b.extend_from_slice(&chunk[..n]);
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        let _ = done.send(());
    });
}

fn kill(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// End a child that may be at a prompt on the terminal: SIGTERM, up to
/// [`TERM_GRACE`] to end (ssh restores the terminal's echo then), then
/// SIGKILL. Always reaped.
fn terminate(child: &mut Child) {
    use rustix::process::{Pid, Signal, kill_process};
    if kill_process(Pid::from_child(child), Signal::TERM).is_ok() {
        let until = Instant::now() + TERM_GRACE;
        while Instant::now() < until {
            match child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                Err(_) => break,
            }
        }
    }
    kill(child);
}

/// Whether `child` has not been collected yet (running, or ended and not
/// yet waited for): only then is its pid, and so the id of its process
/// group, sure not to be reused. Looked at without collecting it.
fn uncollected(child: &Child) -> Option<rustix::process::Pid> {
    use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};
    let pid = Pid::from_child(child);
    let opts = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
    waitid(WaitId::Pid(pid), opts).ok().map(|_| pid)
}

/// End a child that runs in a process group of its own (its pid is the
/// group's id) at once: SIGKILL to the whole group, sent only while the
/// child has not been collected, then the child is collected.
fn kill_group(child: &mut Child) {
    use rustix::process::{Signal, kill_process_group};
    if let Some(pid) = uncollected(child) {
        let _ = kill_process_group(pid, Signal::KILL);
    }
    kill(child);
}

/// End a child that runs in a process group of its own, gently: SIGTERM to
/// the group, up to [`TERM_GRACE`] for the child to end, then SIGKILL to the
/// group (whatever of it is left: a wrapper's own children). The child is
/// looked at without being collected (`waitid` with `WNOWAIT`), so both
/// signals reach the group before its id can be reused.
fn terminate_group(child: &mut Child) {
    use rustix::process::{Signal, WaitId, WaitIdOptions, kill_process_group, waitid};
    if let Some(pid) = uncollected(child) {
        if kill_process_group(pid, Signal::TERM).is_ok() {
            let until = Instant::now() + TERM_GRACE;
            let opts = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
            while Instant::now() < until {
                match waitid(WaitId::Pid(pid), opts) {
                    Ok(Some(_)) => break,
                    Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                    Err(_) => break,
                }
            }
        }
    }
    kill_group(child);
}

fn spawn_error(binary: &str, e: std::io::Error) -> SshError {
    if e.kind() == std::io::ErrorKind::NotFound {
        SshError::NotFound(binary.to_string())
    } else {
        SshError::Spawn(e)
    }
}

/// A client that was started and then could not be waited for (not
/// [`SshError::Spawn`], which means that no client ran).
fn wait_failed(host: &Remote, e: &std::io::Error) -> SshError {
    SshError::failed(
        &host.name,
        None,
        &format!("waiting for the ssh client failed: {e}"),
    )
}

fn failed(host: &Remote, out: &Output) -> SshError {
    SshError::failed(&host.name, out.code, &out.stderr)
}

/// A file held open by path only (`O_PATH`: a socket cannot be opened
/// for reading or writing), not followed if a link, like
/// `symlink_metadata`. While it is held its inode cannot be given out
/// again, so the same device and inode at the path is this very file,
/// however it was written to or had its mode changed meanwhile; time
/// stamps would tell neither (a change time changes with every write, and
/// a coarse or missing birth time does not rule out an inode number freed
/// and given out again at once).
#[derive(Debug)]
struct HeldFile {
    fd: std::os::fd::OwnedFd,
}

impl HeldFile {
    /// The file at `p`, held; `None` when nothing is there.
    fn open(p: &Path) -> Result<Option<HeldFile>, SshError> {
        use rustix::fs::{Mode, OFlags};
        match rustix::fs::open(
            p,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => Ok(Some(HeldFile { fd })),
            Err(rustix::io::Errno::NOENT) => Ok(None),
            Err(e) => Err(SshError::Runtime(format!(
                "looking at {}: {e}",
                p.display()
            ))),
        }
    }

    /// Whether the file at `p` (a link itself, not followed) is this one.
    fn is_at(&self, p: &Path) -> bool {
        match (rustix::fs::lstat(p), rustix::fs::fstat(&self.fd)) {
            (Ok(there), Ok(held)) => there.st_dev == held.st_dev && there.st_ino == held.st_ino,
            _ => false,
        }
    }
}

fn remove_if_exists(p: &Path) -> Result<(), SshError> {
    match std::fs::remove_file(p) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(SshError::Runtime(format!("removing {}: {e}", p.display()))),
    }
}

/// `p` fits a socket address with ssh's temporary suffix, and ssh reads it
/// as written: no whitespace (an option value ends there), no `%` (ssh
/// expands `%h` and the like), no `$` (ssh expands `${VAR}` from its
/// environment, and fails on one that is not set), no quotes, backslashes
/// or control characters.
pub fn control_path_fits(p: &Path) -> Result<(), SshError> {
    let text = p.to_string_lossy();
    if text
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || "%$\"'\\".contains(c))
    {
        return Err(SshError::Runtime(format!(
            "the SSH control socket path {:?} contains a character ssh would misread \
             (whitespace, %, $, a quote, a backslash or a control character); set \
             AGENT_SWARM_RUNTIME_DIR to a plain path",
            p.display().to_string()
        )));
    }
    let n = p.as_os_str().len();
    if n > MAX_CONTROL_PATH {
        return Err(SshError::Runtime(format!(
            "the SSH control socket path {} is {n} bytes long; the limit is {MAX_CONTROL_PATH} \
             (a Unix socket address holds 107 bytes and ssh adds 17); set \
             AGENT_SWARM_RUNTIME_DIR to a shorter directory",
            p.display()
        )));
    }
    Ok(())
}

/// Whether `dir` may hold control sockets, creating nothing: `Ok(false)`
/// when it does not exist (nothing can be in it), `Ok(true)` when it is a
/// directory owned by this user that nobody else can enter, an error
/// otherwise (anyone who can reach a socket can use the connection, and
/// anyone who can write there can put a socket of their own in its place).
/// A symbolic link is looked at before it is followed: it is used only when
/// it is this user's own, and then what it leads to is checked.
pub fn check_private_dir(dir: &Path) -> Result<bool, SshError> {
    let uid = util::current_uid();
    match std::fs::symlink_metadata(dir) {
        Ok(l) if l.file_type().is_symlink() && l.uid() != uid => {
            return Err(SshError::Runtime(format!(
                "{} is a symbolic link owned by uid {}, not by you (uid {uid}); refusing to \
                 use SSH control sockets there; remove it, or set AGENT_SWARM_RUNTIME_DIR to a \
                 directory of your own",
                dir.display(),
                l.uid()
            )));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(SshError::Runtime(format!("{}: {e}", dir.display()))),
    }
    let meta = match std::fs::metadata(dir) {
        Ok(m) => m,
        // (A link of this user's that leads nowhere: nothing is there.)
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(SshError::Runtime(format!("{}: {e}", dir.display()))),
    };
    if !meta.is_dir() {
        return Err(SshError::Runtime(format!(
            "{} is not a directory; refusing to use SSH control sockets there; remove it, or \
             set AGENT_SWARM_RUNTIME_DIR to another directory",
            dir.display()
        )));
    }
    if meta.uid() != uid || meta.mode() & 0o077 != 0 {
        return Err(SshError::Runtime(format!(
            "{} (owner uid {}, mode {:o}) must be owned by you (uid {uid}) and closed to \
             others (0700); refusing to use SSH control sockets there; if it is yours, \
             `chmod 700` it, otherwise remove it or set AGENT_SWARM_RUNTIME_DIR to another \
             directory",
            dir.display(),
            meta.uid(),
            meta.mode() & 0o7777
        )));
    }
    Ok(true)
}

/// Create `dir` (0700) if missing; refuse it unless it is a directory owned
/// by this user that nobody else can enter ([`check_private_dir`]).
pub fn ensure_private_dir(dir: &Path) -> Result<(), SshError> {
    if check_private_dir(dir)? {
        return Ok(());
    }
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|e| SshError::Runtime(format!("creating {}: {e}", dir.display())))?;
    if check_private_dir(dir)? {
        Ok(())
    } else {
        Err(SshError::Runtime(format!(
            "{} is gone right after it was created",
            dir.display()
        )))
    }
}

/// The pid in `-O check`'s "Master running (pid=N)".
pub fn parse_master_pid(stderr: &str) -> Option<u32> {
    let rest = &stderr[stderr.find("(pid=")? + 5..];
    rest[..rest.find(')')?].parse().ok()
}

/// The remote shell command line that runs agent-swarm at `bin` with
/// `args`. ssh joins its arguments with spaces and hands them to the
/// remote login shell, so every word is quoted with [`remote_quote`]; a
/// leading `~/` becomes `"$HOME"/...` (a tilde does not expand inside
/// quotes). Reads the same in POSIX shells and in fish.
pub fn remote_command(bin: &str, args: &[String]) -> String {
    let prog = if bin == "~" {
        "\"$HOME\"".to_string()
    } else if let Some(rest) = bin.strip_prefix("~/") {
        format!("\"$HOME\"/{}", remote_quote(rest))
    } else {
        let q = remote_quote(bin);
        // A plain word first on the line is read as an assignment when it
        // holds `=` (`x=y/agent-swarm` would run the first argument), and
        // a keyword as the keyword: quoted, either is the program's name.
        if q == bin && (bin.contains('=') || SHELL_KEYWORDS.contains(&bin)) {
            format!("'{bin}'")
        } else {
            q
        }
    };
    std::iter::once(prog)
        .chain(args.iter().map(|a| remote_quote(a)))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Words that sh, bash, zsh or fish read as a keyword first on a command
/// line (those that [`remote_quote`] would leave plain).
const SHELL_KEYWORDS: &[&str] = &[
    "and",
    "begin",
    "builtin",
    "case",
    "command",
    "coproc",
    "do",
    "done",
    "elif",
    "else",
    "end",
    "esac",
    "exec",
    "fi",
    "for",
    "foreach",
    "function",
    "if",
    "in",
    "nocorrect",
    "noglob",
    "not",
    "or",
    "repeat",
    "select",
    "switch",
    "then",
    "time",
    "until",
    "while",
];

/// One word of a remote command line, quoted so that POSIX shells and fish
/// read it the same: runs of ordinary characters in single quotes, and
/// each `'` and `\` outside them as `\'` and `\\` (inside single quotes
/// fish reads `\\` and `\'` as escapes, POSIX shells do not; outside
/// quotes both mean the character). A plain word stays as it is; the
/// empty word is `''`. ([`util::sh_quote`], for local `sh` only, keeps
/// backslashes inside the quotes.)
pub fn remote_quote(s: &str) -> String {
    if s.is_empty() {
        return "''".to_string();
    }
    // A leading `=` stays quoted: zsh rewrites `=word` into the path of
    // the command `word` (or fails when there is none).
    if !s.starts_with('=')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./:=,+@".contains(c))
    {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len() + 2);
    let mut quoted = false;
    for c in s.chars() {
        if c == '\'' || c == '\\' {
            if quoted {
                out.push('\'');
                quoted = false;
            }
            out.push('\\');
            out.push(c);
        } else {
            if !quoted {
                out.push('\'');
                quoted = true;
            }
            out.push(c);
        }
    }
    if quoted {
        out.push('\'');
    }
    out
}

/// The error ssh's own failure (exit 255) stands for, from its stderr
/// (ssh's messages are not translated). `None`: not one ssh explains (the
/// remote command may have exited 255 itself).
pub fn classify(host: &Remote, out: &Output) -> Option<SshError> {
    if out.code != Some(255) {
        return None;
    }
    let e = out.stderr.as_str();
    // Only a client talking to an open shared connection prints this: the
    // machine refused one more session on it (its MaxSessions).
    if e.contains(SESSION_REFUSED) {
        return Some(SshError::SessionRefused {
            host: host.name.clone(),
        });
    }
    if e.contains(GUARD_STOPPED) {
        return Some(SshError::NotConnected(host.name.clone()));
    }
    // "Control socket connect(...): Connection refused" is about a stale
    // socket, not the machine.
    let lines: Vec<&str> = e
        .lines()
        .map(str::trim)
        .filter(|l| !l.starts_with("Control socket connect("))
        .collect();
    let has = |needle: &str| lines.iter().find(|l| l.contains(needle)).copied();
    if has("Permission denied").is_some() {
        return Some(SshError::AuthFailed {
            host: host.name.clone(),
            dest: host.dest.clone(),
        });
    }
    if has("Host key verification failed").is_some()
        || has("REMOTE HOST IDENTIFICATION HAS CHANGED").is_some()
    {
        return Some(SshError::HostKey {
            host: host.name.clone(),
            dest: host.dest.clone(),
        });
    }
    for needle in [
        "Could not resolve hostname",
        "Connection refused",
        "Connection timed out",
        "No route to host",
        "Network is unreachable",
    ] {
        if let Some(l) = has(needle) {
            return Some(SshError::unreachable(
                &host.name,
                l.strip_prefix("ssh: ").unwrap_or(l),
            ));
        }
    }
    if let Some(l) = has("too long for Unix domain socket") {
        return Some(SshError::Runtime(remote_text(l)));
    }
    None
}

/// Holds a connect lock: an exclusive `flock` on the lock file, released
/// when this is dropped (the file is closed) or, by the kernel, when the
/// process dies, so there is no stale lock to take over. The file itself
/// is never removed: a taker that opened it before the removal would lock
/// a file nobody else sees.
#[derive(Debug)]
struct ConnectLock {
    _file: std::fs::File,
}

#[derive(Debug)]
enum LockError {
    Timeout,
    Cancelled,
    Io(std::io::Error),
}

/// Take the lock on `path` (created 0600 if missing; never through a
/// symbolic link), polling until `deadline`.
fn acquire_lock(path: &Path, deadline: Instant) -> Result<ConnectLock, LockError> {
    acquire_lock_noting(path, deadline, None, Duration::MAX, &mut || {})
}

/// [`acquire_lock`] that also gives up once `cancel` is set, and calls
/// `busy` once when the lock is still taken `note_after` after the first
/// try (`Duration::ZERO`: when the first try finds it taken).
fn acquire_lock_noting(
    path: &Path,
    deadline: Instant,
    cancel: Option<&AtomicBool>,
    note_after: Duration,
    busy: &mut dyn FnMut(),
) -> Result<ConnectLock, LockError> {
    use rustix::fs::{FlockOperation, flock};
    use rustix::io::Errno;
    let start = Instant::now();
    let mut noted = false;
    // Close-on-exec: the ssh opener started while the lock is held does not
    // inherit it (a child holding the descriptor would hold the lock after
    // this one lets go). Never through a symbolic link: one planted at the
    // lock's name would otherwise have a file created wherever it points.
    let fd = rustix::fs::open(
        path,
        rustix::fs::OFlags::RDWR
            | rustix::fs::OFlags::CREATE
            | rustix::fs::OFlags::NOFOLLOW
            | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::from_raw_mode(0o600),
    )
    .map_err(|e| {
        LockError::Io(if e == Errno::LOOP {
            std::io::Error::other("it is a symbolic link, which is not followed; remove it")
        } else {
            e.into()
        })
    })?;
    let file = std::fs::File::from(fd);
    loop {
        match flock(&file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => return Ok(ConnectLock { _file: file }),
            Err(e) if e == Errno::WOULDBLOCK => {
                if !noted && start.elapsed() >= note_after {
                    noted = true;
                    busy();
                }
            }
            Err(e) if e == Errno::INTR => {}
            Err(e) => return Err(LockError::Io(e.into())),
        }
        if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
            return Err(LockError::Cancelled);
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(LockError::Timeout);
        }
        std::thread::sleep(Duration::from_millis(25).min(deadline - now));
    }
}

/// `list` as owned strings.
fn strings(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

mod stream;

#[cfg(test)]
mod tests;
