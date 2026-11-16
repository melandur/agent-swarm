//! tmux driver bound to one dedicated server socket.
//!
//! Every invocation passes `-L <socket>`, so agent-swarm never talks to the
//! user's default tmux server. Every call except [`Tmux::attach`] runs under a
//! hard timeout: on expiry the child is killed and [`TmuxError::Timeout`] is
//! returned, so a wedged tmux server can never hang agent-swarm.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::core::perf;

/// Field separator for `-F` formats (ASCII unit separator).
pub const SEP: char = '\u{1f}';

/// Format for the one-call status snapshot. The fields after
/// `pane_current_path` (dead signal, dead time, server start time, server
/// pid) are counted from the end, so a path containing the separator still
/// parses.
pub const PANE_FORMAT: &str = "#{session_name}\u{1f}#{window_index}\u{1f}#{pane_index}\u{1f}#{pane_id}\u{1f}#{pane_pid}\u{1f}#{pane_dead}\u{1f}#{pane_dead_status}\u{1f}#{pane_current_command}\u{1f}#{window_activity}\u{1f}#{session_attached}\u{1f}#{pane_width}\u{1f}#{pane_height}\u{1f}#{pane_current_path}\u{1f}#{pane_dead_signal}\u{1f}#{pane_dead_time}\u{1f}#{start_time}\u{1f}#{pid}";

/// Fields of [`PANE_FORMAT`] before `pane_current_path`.
const LEADING_FIELDS: usize = 12;
/// Fields of [`PANE_FORMAT`] after `pane_current_path`.
const TRAILING_FIELDS: usize = 4;

/// First words of the text tmux draws into a dead pane (our
/// `remain-on-exit-format`); stripped from captured death tails.
pub const DEAD_BANNER: &str = "[agent-swarm] pane exited";

/// Format printed by `new-session -P`.
const NEW_SESSION_FORMAT: &str = "#{pane_pid}\u{1f}#{pane_id}\u{1f}#{start_time}\u{1f}#{pid}";

#[derive(Debug, thiserror::Error)]
pub enum TmuxError {
    #[error("tmux binary '{0}' not found; install tmux or set [tmux] binary")]
    NotFound(String),
    #[error("failed to run tmux: {0}")]
    Spawn(std::io::Error),
    #[error("tmux {op} timed out after {ms} ms (killed); the tmux server may be wedged")]
    Timeout { op: &'static str, ms: u64 },
    #[error("no tmux server running on socket '{0}'")]
    NoServer(String),
    #[error("tmux session '{0}' not found")]
    SessionNotFound(String),
    #[error("tmux session '{0}' already exists")]
    DuplicateSession(String),
    #[error("tmux {op} failed (exit {code:?}): {stderr}")]
    Failed {
        op: &'static str,
        code: Option<i32>,
        stderr: String,
    },
    #[error("tmux i/o error: {0}")]
    Io(#[from] std::io::Error),
}

/// Raw result of one tmux invocation.
#[derive(Debug, Clone)]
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

/// The primary pane of one tmux session, as seen by `list-panes -a`.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct PaneInfo {
    pub session_name: String,
    pub window_index: u32,
    pub pane_index: u32,
    pub pane_id: String,
    pub pid: Option<u32>,
    pub dead: bool,
    pub dead_status: Option<i32>,
    /// Signal that killed the pane's program (dead panes).
    pub dead_signal: Option<i32>,
    /// When the pane's program exited, unix seconds (dead panes).
    pub dead_time: Option<i64>,
    pub current_command: String,
    pub current_path: String,
    /// Unix seconds of the last window activity.
    pub activity: i64,
    pub attached: u32,
    pub width: u16,
    pub height: u16,
    /// Number of panes in the session.
    pub pane_count: u32,
}

/// All sessions on the server, from exactly one tmux call.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub struct TmuxSnapshot {
    /// False when no server is running (then `sessions` is empty).
    pub server_running: bool,
    pub taken_at_ms: i64,
    /// Primary pane per session name: the first live pane by
    /// (window, pane) index, or the first pane if all are dead.
    pub sessions: HashMap<String, PaneInfo>,
    /// The server's `start_time` (unix seconds), when it has sessions.
    pub server_start: Option<i64>,
    /// The server's pid, when it has sessions.
    pub server_pid: Option<u32>,
}

impl TmuxSnapshot {
    pub fn get(&self, session_name: &str) -> Option<&PaneInfo> {
        self.sessions.get(session_name)
    }

    /// Parse `list-panes -a -F PANE_FORMAT` output.
    pub fn parse(text: &str, taken_at_ms: i64) -> TmuxSnapshot {
        let mut sessions: HashMap<String, PaneInfo> = HashMap::new();
        let mut server_start = None;
        let mut server_pid = None;
        for line in text.lines() {
            let f: Vec<&str> = line.split(SEP).collect();
            if f.len() < LEADING_FIELDS + 1 {
                continue;
            }
            // Lines without the trailing fields (older format) still parse.
            let (path_end, tail): (usize, &[&str]) = if f.len() > LEADING_FIELDS + TRAILING_FIELDS {
                let end = f.len() - TRAILING_FIELDS;
                (end, &f[end..])
            } else {
                (f.len(), &[])
            };
            let field = |i: usize| tail.get(i).copied().unwrap_or("");
            if let Ok(s) = field(2).parse::<i64>() {
                server_start = Some(s);
            }
            if let Ok(p) = field(3).parse::<u32>() {
                server_pid = Some(p);
            }
            let pane = PaneInfo {
                session_name: f[0].to_string(),
                window_index: f[1].parse().unwrap_or(0),
                pane_index: f[2].parse().unwrap_or(0),
                pane_id: f[3].to_string(),
                pid: f[4].parse().ok(),
                dead: f[5] == "1",
                dead_status: f[6].parse().ok(),
                dead_signal: field(0).parse().ok(),
                dead_time: field(1).parse().ok(),
                current_command: f[7].to_string(),
                activity: f[8].parse().unwrap_or(0),
                attached: f[9].parse().unwrap_or(0),
                width: f[10].parse().unwrap_or(0),
                height: f[11].parse().unwrap_or(0),
                current_path: f[LEADING_FIELDS..path_end].join("\u{1f}"),
                pane_count: 1,
            };
            match sessions.get_mut(&pane.session_name) {
                None => {
                    sessions.insert(pane.session_name.clone(), pane);
                }
                Some(existing) => {
                    let count = existing.pane_count + 1;
                    let better = match (existing.dead, pane.dead) {
                        (true, false) => true,
                        (false, true) => false,
                        _ => {
                            (pane.window_index, pane.pane_index)
                                < (existing.window_index, existing.pane_index)
                        }
                    };
                    // Activity is per window; keep the most recent.
                    let activity = existing.activity.max(pane.activity);
                    if better {
                        *existing = pane;
                    }
                    existing.pane_count = count;
                    existing.activity = activity;
                }
            }
        }
        TmuxSnapshot {
            server_running: true,
            taken_at_ms,
            sessions,
            server_start,
            server_pid,
        }
    }
}

/// What `new-session -P` reports about the session it created.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewSessionInfo {
    pub pane_pid: Option<u32>,
    pub pane_id: String,
    /// The server's `start_time`, unix seconds.
    pub server_start: Option<i64>,
    pub server_pid: Option<u32>,
}

impl NewSessionInfo {
    fn parse(text: &str) -> NewSessionInfo {
        let line = text.lines().find(|l| l.contains(SEP)).unwrap_or("");
        let f: Vec<&str> = line.split(SEP).collect();
        let get = |i: usize| f.get(i).copied().unwrap_or("").trim();
        NewSessionInfo {
            pane_pid: get(0).parse().ok(),
            pane_id: get(1).to_string(),
            server_start: get(2).parse().ok(),
            server_pid: get(3).parse().ok(),
        }
    }
}

/// Parameters for [`Tmux::new_session`].
#[derive(Debug, Clone)]
pub struct NewSessionSpec<'a> {
    pub name: &'a str,
    pub cwd: &'a Path,
    pub env: &'a [(String, String)],
    /// Program and arguments; empty = the server's default shell.
    pub argv: &'a [String],
    pub width: u16,
    pub height: u16,
    /// Config file loaded only if this call starts the server.
    pub server_conf: Option<&'a Path>,
    /// Command prefix tmux runs under (`systemd-run ... --`); empty: direct.
    pub wrap: &'a [String],
    /// tmux commands run before `new-session` in the same invocation (the
    /// server-wide options of [`ServerOptions::runtime_commands`], so a
    /// server started by an older binary gets them too).
    pub before: &'a [Vec<String>],
}

/// Options applied to the dedicated server when it starts.
#[derive(Debug, Clone, PartialEq)]
pub struct ServerOptions {
    pub history_limit: u32,
    pub detach_key: String,
    pub load_user_config: bool,
    pub home: Option<PathBuf>,
}

impl ServerOptions {
    /// Render the generated tmux.conf.
    pub fn render(&self) -> String {
        let mut s = String::from("# generated by agent-swarm; changes are overwritten\n");
        if self.load_user_config {
            if let Some(h) = &self.home {
                for p in [h.join(".tmux.conf"), h.join(".config/tmux/tmux.conf")] {
                    s.push_str(&format!(
                        "source-file -q {}\n",
                        tmux_quote(&p.to_string_lossy())
                    ));
                }
            }
        }
        s.push_str(&format!(
            "set-option -g history-limit {}\n",
            self.history_limit
        ));
        s.push_str("set-option -s escape-time 10\n");
        s.push_str("set-option -s extended-keys on\n");
        // Keep every pane whose program exited, clean or not, so the status
        // pass can record the exit status/signal and the last lines before
        // it reaps the pane (see `runtime_commands`).
        for cmd in self.runtime_commands() {
            let words: Vec<String> = cmd.iter().map(|w| tmux_quote(w)).collect();
            s.push_str(&words.join(" "));
            s.push('\n');
        }
        s.push_str("set-option -g exit-empty on\n");
        s.push_str(&format!(
            "bind-key -n {} detach-client\n",
            tmux_quote(&self.detach_key)
        ));
        s
    }

    /// Server-wide settings death records depend on. They are in the
    /// generated tmux.conf and are also sent with every `new-session`, so a
    /// server started by an older agent-swarm (or one whose config was
    /// changed) gets them too:
    ///
    /// * `remain-on-exit on`: a pane whose program exits stays (dead) until
    ///   the status pass has recorded why and reaped it;
    /// * `remain-on-exit-format`: the line shown in a dead pane;
    /// * a `pane-died` hook (at index 99, so the user's own `pane-died`
    ///   hooks keep working) that detaches clients from a session whose
    ///   program exited cleanly, as if the session had closed. A failed
    ///   pane stays on screen so the user sees what happened.
    pub fn runtime_commands(&self) -> Vec<Vec<String>> {
        let w = |v: &[&str]| v.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
        vec![
            w(&["set-option", "-gw", "remain-on-exit", "on"]),
            vec![
                "set-option".into(),
                "-gw".into(),
                "remain-on-exit-format".into(),
                format!(
                    "{DEAD_BANNER} (#{{?pane_dead_signal,signal #{{pane_dead_signal}},status #{{pane_dead_status}}}}) - press {} to leave",
                    self.detach_key
                ),
            ],
            w(&[
                "set-hook",
                "-g",
                "pane-died[99]",
                "if-shell -F '#{==:#{pane_dead_status},0}' { run-shell -C 'detach-client -s =#{session_name}' }",
            ]),
        ]
    }
}

/// Quote a word for tmux's config parser.
fn tmux_quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./~+@%:".contains(c))
    {
        return s.to_string();
    }
    if s.contains('\'') && !s.contains(['"', '$', '\\', '~']) {
        // Double quotes keep embedded single quotes readable for tmux.
        return format!("\"{s}\"");
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// A tmux client bound to one server socket.
#[derive(Debug, Clone)]
pub struct Tmux {
    binary: String,
    socket: String,
    timeout: Duration,
}

impl Tmux {
    pub fn new(binary: &str, socket: &str, timeout: Duration) -> Tmux {
        Tmux {
            binary: binary.to_string(),
            socket: socket.to_string(),
            timeout,
        }
    }

    pub fn socket_name(&self) -> &str {
        &self.socket
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// The socket file path tmux uses for `-L <name>`.
    pub fn socket_path(&self) -> PathBuf {
        let base = std::env::var_os("TMUX_TMPDIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        base.join(format!("tmux-{}", current_uid()))
            .join(&self.socket)
    }

    /// The tmux binary this client runs.
    pub fn binary(&self) -> &str {
        &self.binary
    }

    /// Run tmux with `args` (after `-L <socket>`), with the timeout applied.
    pub fn run(
        &self,
        op: &'static str,
        args: &[&str],
        stdin: Option<&[u8]>,
    ) -> Result<Output, TmuxError> {
        self.run_wrapped(op, &[], args, stdin)
    }

    /// [`Tmux::run`] under a command prefix (`wrap[0] wrap[1..] tmux -L ...`),
    /// e.g. `systemd-run --user --scope ... --`. The timeout covers the
    /// wrapper too.
    pub fn run_wrapped(
        &self,
        op: &'static str,
        wrap: &[String],
        args: &[&str],
        stdin: Option<&[u8]>,
    ) -> Result<Output, TmuxError> {
        let start = Instant::now();
        let mut cmd = match wrap.split_first() {
            Some((prog, rest)) => {
                let mut c = Command::new(prog);
                c.args(rest).arg(&self.binary);
                c
            }
            None => Command::new(&self.binary),
        };
        cmd.arg("-L").arg(&self.socket).args(args);
        cmd.stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                TmuxError::NotFound(wrap.first().unwrap_or(&self.binary).clone())
            } else {
                TmuxError::Spawn(e)
            }
        })?;

        if let (Some(data), Some(mut pipe)) = (stdin, child.stdin.take()) {
            let data = data.to_vec();
            std::thread::spawn(move || {
                let _ = pipe.write_all(&data);
            });
        }
        let (tx, rx) = mpsc::channel::<(bool, Vec<u8>)>();
        if let Some(mut out) = child.stdout.take() {
            let tx = tx.clone();
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = out.read_to_end(&mut buf);
                let _ = tx.send((true, buf));
            });
        }
        if let Some(mut err) = child.stderr.take() {
            let tx = tx.clone();
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = err.read_to_end(&mut buf);
                let _ = tx.send((false, buf));
            });
        }
        drop(tx);

        let deadline = start + self.timeout;
        let ms = u64::try_from(self.timeout.as_millis()).unwrap_or(u64::MAX);
        let mut stdout: Option<Vec<u8>> = None;
        let mut stderr: Option<Vec<u8>> = None;
        while stdout.is_none() || stderr.is_none() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(remaining) {
                Ok((true, b)) => stdout = Some(b),
                Ok((false, b)) => stderr = Some(b),
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    perf::record("tmux.timeout", start.elapsed());
                    log::warn!("tmux {op} timed out after {ms} ms; killed");
                    return Err(TmuxError::Timeout { op, ms });
                }
            }
        }
        // Pipes are closed; the process is exiting. Reap it within the
        // remaining budget.
        let status = loop {
            match child.try_wait()? {
                Some(s) => break s,
                None if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(TmuxError::Timeout { op, ms });
                }
                None => std::thread::sleep(Duration::from_micros(200)),
            }
        };
        perf::record("tmux.call", start.elapsed());
        let out = Output {
            stdout: String::from_utf8_lossy(&stdout.unwrap_or_default()).into_owned(),
            stderr: String::from_utf8_lossy(&stderr.unwrap_or_default())
                .trim()
                .to_string(),
            code: status.code(),
        };
        log::trace!(
            "tmux {op} {:?} -> {:?} in {:?}",
            args,
            out.code,
            start.elapsed()
        );
        Ok(out)
    }

    /// Run and map a non-zero exit to a typed error.
    fn run_ok(
        &self,
        op: &'static str,
        args: &[&str],
        stdin: Option<&[u8]>,
        target: Option<&str>,
    ) -> Result<String, TmuxError> {
        let out = self.run(op, args, stdin)?;
        if out.success() {
            return Ok(out.stdout);
        }
        Err(self.classify(op, &out, target))
    }

    fn classify(&self, op: &'static str, out: &Output, target: Option<&str>) -> TmuxError {
        let e = out.stderr.as_str();
        if is_no_server(e) {
            TmuxError::NoServer(self.socket.clone())
        } else if e.contains("can't find session")
            || e.contains("session not found")
            || e.contains("can't find pane")
            || e.contains("can't find window")
        {
            TmuxError::SessionNotFound(target.unwrap_or("?").to_string())
        } else if e.contains("duplicate session") {
            TmuxError::DuplicateSession(target.unwrap_or("?").to_string())
        } else {
            TmuxError::Failed {
                op,
                code: out.code,
                stderr: e.to_string(),
            }
        }
    }

    /// `tmux -V`.
    pub fn version(&self) -> Result<String, TmuxError> {
        let start = Instant::now();
        let out = Command::new(&self.binary)
            .arg("-V")
            .stdin(Stdio::null())
            .output()
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    TmuxError::NotFound(self.binary.clone())
                } else {
                    TmuxError::Spawn(e)
                }
            })?;
        perf::record("tmux.call", start.elapsed());
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    /// The one-call snapshot used by every status pass. A missing server is
    /// not an error: it yields an empty snapshot with `server_running=false`.
    pub fn list_panes(&self) -> Result<TmuxSnapshot, TmuxError> {
        let t = Instant::now();
        let out = self.run("list-panes", &["list-panes", "-a", "-F", PANE_FORMAT], None)?;
        let now = crate::core::util::now_ms();
        let snap = if out.success() {
            TmuxSnapshot::parse(&out.stdout, now)
        } else if is_no_server(&out.stderr) {
            TmuxSnapshot {
                server_running: false,
                taken_at_ms: now,
                ..TmuxSnapshot::default()
            }
        } else {
            return Err(self.classify("list-panes", &out, None));
        };
        perf::record("tmux.list_panes", t.elapsed());
        Ok(snap)
    }

    /// Whether a server is running on our socket.
    pub fn server_running(&self) -> Result<bool, TmuxError> {
        let out = self.run(
            "list-sessions",
            &["list-sessions", "-F", "#{session_name}"],
            None,
        )?;
        if out.success() {
            Ok(true)
        } else if is_no_server(&out.stderr) {
            Ok(false)
        } else {
            Err(self.classify("list-sessions", &out, None))
        }
    }

    /// Names of all sessions on the server (empty if no server).
    pub fn list_session_names(&self) -> Result<Vec<String>, TmuxError> {
        let out = self.run(
            "list-sessions",
            &["list-sessions", "-F", "#{session_name}"],
            None,
        )?;
        if out.success() {
            Ok(out
                .stdout
                .lines()
                .map(str::to_string)
                .filter(|l| !l.is_empty())
                .collect())
        } else if is_no_server(&out.stderr) {
            Ok(Vec::new())
        } else {
            Err(self.classify("list-sessions", &out, None))
        }
    }

    pub fn has_session(&self, name: &str) -> Result<bool, TmuxError> {
        let target = session_target(name);
        let out = self.run("has-session", &["has-session", "-t", &target], None)?;
        if out.success() {
            return Ok(true);
        }
        match self.classify("has-session", &out, Some(name)) {
            TmuxError::NoServer(_) | TmuxError::SessionNotFound(_) => Ok(false),
            e => Err(e),
        }
    }

    /// Create a detached session running `argv` in `cwd`; reports the new
    /// pane and the server (one tmux call, `new-session -P`).
    pub fn new_session(&self, spec: &NewSessionSpec<'_>) -> Result<NewSessionInfo, TmuxError> {
        let t = Instant::now();
        let mut args: Vec<String> = Vec::new();
        if let Some(conf) = spec.server_conf {
            args.push("-f".into());
            args.push(conf.to_string_lossy().into_owned());
        }
        for cmd in spec.before {
            args.extend(cmd.iter().cloned());
            args.push(";".into());
        }
        args.extend([
            "new-session".into(),
            "-d".into(),
            "-P".into(),
            "-F".into(),
            NEW_SESSION_FORMAT.into(),
            "-s".into(),
            spec.name.to_string(),
            "-x".into(),
            spec.width.to_string(),
            "-y".into(),
            spec.height.to_string(),
            "-c".into(),
            spec.cwd.to_string_lossy().into_owned(),
        ]);
        for (k, v) in spec.env {
            args.push("-e".into());
            args.push(format!("{k}={v}"));
        }
        match spec.argv.len() {
            0 => {}
            // A single argument would be run through `default-shell -c`;
            // wrap it so tmux always execs directly (no shell quoting).
            1 => {
                args.push("--".into());
                args.push("env".into());
                args.push(spec.argv[0].clone());
            }
            _ => {
                args.push("--".into());
                args.extend(spec.argv.iter().cloned());
            }
        }
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = self.run_wrapped("new-session", spec.wrap, &refs, None)?;
        if !out.success() {
            return Err(self.classify("new-session", &out, Some(spec.name)));
        }
        perf::record("tmux.new_session", t.elapsed());
        Ok(NewSessionInfo::parse(&out.stdout))
    }

    /// The running server's pid and start time (`None` when no server).
    pub fn server_info(&self) -> Result<Option<(u32, i64)>, TmuxError> {
        let out = self.run(
            "display-message",
            &["display-message", "-p", "#{pid}\u{1f}#{start_time}"],
            None,
        )?;
        if out.success() {
            let mut f = out.stdout.trim().split(SEP);
            let pid = f.next().and_then(|p| p.parse().ok());
            let start = f.next().and_then(|p| p.parse().ok());
            return Ok(pid.zip(start));
        }
        if is_no_server(&out.stderr) {
            return Ok(None);
        }
        Err(self.classify("display-message", &out, None))
    }

    /// Capture the last `lines` lines of several panes (by pane id, `%N`)
    /// in one tmux call. Panes that are gone are missing from the result.
    /// Used to keep the last output of dead panes before they are reaped.
    pub fn capture_panes(
        &self,
        pane_ids: &[&str],
        lines: usize,
    ) -> Result<HashMap<String, String>, TmuxError> {
        let mut out = HashMap::new();
        if pane_ids.is_empty() {
            return Ok(out);
        }
        let t = Instant::now();
        let start = format!("-{}", lines.max(1));
        let marks: Vec<String> = pane_ids
            .iter()
            .map(|p| format!("{SEP}agent-swarm-capture {p}{SEP}"))
            .collect();
        let mut args: Vec<&str> = Vec::new();
        for (p, m) in pane_ids.iter().zip(&marks) {
            if !args.is_empty() {
                args.push(";");
            }
            args.extend(["display-message", "-p", m.as_str(), ";"]);
            args.extend(["capture-pane", "-p", "-J", "-t", p, "-S", start.as_str()]);
        }
        let res = self.run("capture-pane", &args, None)?;
        if res.success() {
            let mut current: Option<&str> = None;
            let mut buf = String::new();
            for line in res.stdout.lines() {
                if let Some(id) = line
                    .strip_prefix(SEP)
                    .and_then(|l| l.strip_suffix(SEP))
                    .and_then(|l| l.strip_prefix("agent-swarm-capture "))
                {
                    if let Some(c) = current.take() {
                        out.insert(c.to_string(), std::mem::take(&mut buf));
                    }
                    current = pane_ids.iter().copied().find(|p| *p == id);
                    continue;
                }
                buf.push_str(line);
                buf.push('\n');
            }
            if let Some(c) = current {
                out.insert(c.to_string(), buf);
            }
        } else {
            // One missing pane aborts the whole sequence: fall back to one
            // call per pane.
            for p in pane_ids {
                let r = self.run(
                    "capture-pane",
                    &["capture-pane", "-p", "-J", "-t", p, "-S", start.as_str()],
                    None,
                )?;
                if r.success() {
                    out.insert((*p).to_string(), r.stdout);
                }
            }
        }
        perf::record("tmux.capture_dead", t.elapsed());
        Ok(out)
    }

    /// Kill panes by id (one call; panes that are already gone are fine).
    /// Killing the only pane of a session closes the session.
    pub fn kill_panes(&self, pane_ids: &[&str]) -> Result<(), TmuxError> {
        if pane_ids.is_empty() {
            return Ok(());
        }
        let mut args: Vec<&str> = Vec::new();
        for p in pane_ids {
            if !args.is_empty() {
                args.push(";");
            }
            args.extend(["kill-pane", "-t", p]);
        }
        let out = self.run("kill-pane", &args, None)?;
        if !out.success() && pane_ids.len() > 1 {
            for p in pane_ids {
                let _ = self.run("kill-pane", &["kill-pane", "-t", p], None)?;
            }
        }
        Ok(())
    }

    /// Kill a session. Returns false if it did not exist.
    pub fn kill_session(&self, name: &str) -> Result<bool, TmuxError> {
        let target = session_target(name);
        match self.run_ok(
            "kill-session",
            &["kill-session", "-t", &target],
            None,
            Some(name),
        ) {
            Ok(_) => Ok(true),
            Err(TmuxError::SessionNotFound(_)) | Err(TmuxError::NoServer(_)) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Capture the last `lines` lines (history + visible screen) of the
    /// session's active pane. Trailing blank lines are removed.
    pub fn capture_pane(
        &self,
        name: &str,
        lines: usize,
        escapes: bool,
    ) -> Result<String, TmuxError> {
        let t = Instant::now();
        let target = pane_target(name);
        let start = format!("-{}", lines.max(1));
        let mut args = vec!["capture-pane", "-p", "-J", "-t", &target, "-S", &start];
        if escapes {
            args.push("-e");
        }
        let out = self.run_ok("capture-pane", &args, None, Some(name))?;
        perf::record("tmux.capture_pane", t.elapsed());
        let mut all: Vec<&str> = out.lines().collect();
        while all.last().is_some_and(|l| l.trim().is_empty()) {
            all.pop();
        }
        let skip = all.len().saturating_sub(lines);
        Ok(all[skip..].join("\n"))
    }

    /// Paste `text` into the session via a uniquely named buffer
    /// (`load-buffer -` + `paste-buffer -p -d`, bracketed paste when the
    /// program asked for it), then optionally press Enter as a separate
    /// `send-keys` after `enter_delay`.
    pub fn send_text(
        &self,
        name: &str,
        text: &str,
        enter: bool,
        enter_delay: Duration,
    ) -> Result<(), TmuxError> {
        let t = Instant::now();
        let target = pane_target(name);
        let text = text.strip_suffix('\n').unwrap_or(text);
        if !text.is_empty() {
            let buf = format!(
                "as-send-{}-{}",
                std::process::id(),
                crate::core::util::now_ms()
            );
            self.run_ok(
                "paste",
                &[
                    "load-buffer",
                    "-b",
                    &buf,
                    "-",
                    ";",
                    "paste-buffer",
                    "-p",
                    "-d",
                    "-b",
                    &buf,
                    "-t",
                    &target,
                ],
                Some(text.as_bytes()),
                Some(name),
            )?;
        }
        if enter {
            if !text.is_empty() && !enter_delay.is_zero() {
                std::thread::sleep(enter_delay);
            }
            self.send_keys(name, &["Enter"])?;
        }
        perf::record("tmux.send_text", t.elapsed());
        Ok(())
    }

    /// `send-keys` with tmux key names (e.g. "Enter", "C-c").
    pub fn send_keys(&self, name: &str, keys: &[&str]) -> Result<(), TmuxError> {
        let target = pane_target(name);
        let mut args = vec!["send-keys", "-t", target.as_str()];
        args.extend_from_slice(keys);
        self.run_ok("send-keys", &args, None, Some(name))?;
        Ok(())
    }

    /// Attach the current terminal (blocking, inherits stdio; no timeout).
    /// Inside a client of this same server it switches instead of nesting;
    /// inside another tmux it attaches with `$TMUX` cleared.
    pub fn attach(&self, name: &str) -> Result<(), TmuxError> {
        let target = session_target(name);
        let mut cmd = Command::new(&self.binary);
        cmd.arg("-L").arg(&self.socket);
        let inside_ours = std::env::var("TMUX")
            .ok()
            .is_some_and(|t| t.split(',').next() == Some(&*self.socket_path().to_string_lossy()));
        if inside_ours {
            cmd.args(["switch-client", "-t", &target]);
        } else {
            cmd.env_remove("TMUX")
                .args(["attach-session", "-t", &target]);
        }
        let status = cmd.status().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                TmuxError::NotFound(self.binary.clone())
            } else {
                TmuxError::Spawn(e)
            }
        })?;
        if status.success() {
            Ok(())
        } else {
            Err(TmuxError::Failed {
                op: "attach",
                code: status.code(),
                stderr: String::new(),
            })
        }
    }

    /// Names of paste buffers on the server.
    pub fn list_buffers(&self) -> Result<Vec<String>, TmuxError> {
        let out = self.run(
            "list-buffers",
            &["list-buffers", "-F", "#{buffer_name}"],
            None,
        )?;
        if out.success() {
            Ok(out
                .stdout
                .lines()
                .map(str::to_string)
                .filter(|l| !l.is_empty())
                .collect())
        } else if is_no_server(&out.stderr) {
            Ok(Vec::new())
        } else {
            Err(self.classify("list-buffers", &out, None))
        }
    }

    pub fn delete_buffer(&self, name: &str) -> Result<(), TmuxError> {
        self.run_ok("delete-buffer", &["delete-buffer", "-b", name], None, None)?;
        Ok(())
    }

    /// Read a server/global option value (`show-options -gv`).
    pub fn show_global_option(&self, option: &str) -> Result<String, TmuxError> {
        let out = self.run_ok("show-options", &["show-options", "-gv", option], None, None)?;
        Ok(out.trim().to_string())
    }

    /// Re-apply a config file to a running server.
    pub fn source_file(&self, path: &Path) -> Result<(), TmuxError> {
        let p = path.to_string_lossy();
        self.run_ok("source-file", &["source-file", &p], None, None)?;
        Ok(())
    }

    /// Kill the whole server on our socket (tests, emergency cleanup).
    pub fn kill_server(&self) -> Result<(), TmuxError> {
        match self.run_ok("kill-server", &["kill-server"], None, None) {
            Ok(_) | Err(TmuxError::NoServer(_)) => Ok(()),
            Err(e) => Err(e),
        }
    }
}

/// Exact-match session target (`=name`), never a prefix match.
pub fn session_target(name: &str) -> String {
    format!("={name}")
}

/// The active pane of the session's current window.
pub fn pane_target(name: &str) -> String {
    format!("={name}:")
}

fn is_no_server(stderr: &str) -> bool {
    stderr.contains("no server running")
        || stderr.contains("error connecting to")
        || stderr.contains("server exited unexpectedly")
}

/// Shells whose presence as the foreground command means "idle prompt".
pub fn is_shell_command(cmd: &str) -> bool {
    let base = cmd
        .rsplit('/')
        .next()
        .unwrap_or(cmd)
        .trim_start_matches('-');
    matches!(
        base,
        "sh" | "bash"
            | "zsh"
            | "fish"
            | "dash"
            | "ksh"
            | "mksh"
            | "tcsh"
            | "csh"
            | "nu"
            | "elvish"
            | "xonsh"
            | "pwsh"
            | "ash"
            | "yash"
            | "oksh"
    )
}

fn current_uid() -> u32 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/proc/self")
        .map(|m| m.uid())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(fields: &[&str]) -> String {
        fields.join("\u{1f}")
    }

    #[test]
    fn parse_snapshot_picks_primary_pane() {
        let text = [
            line(&[
                "as-a",
                "0",
                "0",
                "%1",
                "100",
                "0",
                "",
                "bash",
                "1700000000",
                "1",
                "200",
                "50",
                "/tmp",
            ]),
            line(&[
                "as-b",
                "0",
                "0",
                "%2",
                "101",
                "1",
                "3",
                "claude",
                "1700000005",
                "0",
                "200",
                "50",
                "/x",
            ]),
            line(&[
                "as-c",
                "1",
                "0",
                "%4",
                "103",
                "0",
                "",
                "vim",
                "1700000009",
                "0",
                "80",
                "24",
                "/y",
            ]),
            line(&[
                "as-c",
                "0",
                "1",
                "%3",
                "102",
                "1",
                "0",
                "sh",
                "1700000001",
                "0",
                "80",
                "24",
                "/y",
            ]),
            "garbage line".to_string(),
        ]
        .join("\n");
        let s = TmuxSnapshot::parse(&text, 42);
        assert!(s.server_running);
        assert_eq!(s.sessions.len(), 3);
        let a = s.get("as-a").unwrap();
        assert!(!a.dead);
        assert_eq!(a.current_command, "bash");
        assert_eq!(a.pid, Some(100));
        assert_eq!(a.dead_status, None);
        let b = s.get("as-b").unwrap();
        assert!(b.dead);
        assert_eq!(b.dead_status, Some(3));
        // live pane preferred over dead one with lower index
        let c = s.get("as-c").unwrap();
        assert_eq!(c.pane_id, "%4");
        assert_eq!(c.pane_count, 2);
        assert_eq!(c.activity, 1700000009);
    }

    #[test]
    fn parse_snapshot_with_dead_pane_facts_and_server_info() {
        let text = [
            line(&[
                "as-d",
                "0",
                "0",
                "%7",
                "",
                "1",
                "",
                "claude",
                "1700000000",
                "0",
                "200",
                "50",
                "/a\u{1f}b",
                "9",
                "1700000042",
                "1690000000",
                "4242",
            ]),
            line(&[
                "as-e",
                "0",
                "0",
                "%8",
                "",
                "1",
                "0",
                "sh",
                "1700000000",
                "0",
                "200",
                "50",
                "/e",
                "",
                "1700000043",
                "1690000000",
                "4242",
            ]),
        ]
        .join("\n");
        let s = TmuxSnapshot::parse(&text, 1);
        assert_eq!(s.server_start, Some(1690000000));
        assert_eq!(s.server_pid, Some(4242));
        let d = s.get("as-d").unwrap();
        assert!(d.dead);
        assert_eq!(d.pid, None);
        assert_eq!(d.dead_status, None);
        assert_eq!(d.dead_signal, Some(9));
        assert_eq!(d.dead_time, Some(1700000042));
        assert_eq!(d.current_path, "/a\u{1f}b");
        let e = s.get("as-e").unwrap();
        assert_eq!(e.dead_status, Some(0));
        assert_eq!(e.dead_signal, None);
        assert_eq!(e.current_path, "/e");
    }

    #[test]
    fn new_session_info_parses() {
        let i = NewSessionInfo::parse("123\u{1f}%4\u{1f}1690000000\u{1f}99\n");
        assert_eq!(i.pane_pid, Some(123));
        assert_eq!(i.pane_id, "%4");
        assert_eq!(i.server_start, Some(1690000000));
        assert_eq!(i.server_pid, Some(99));
        assert_eq!(NewSessionInfo::parse(""), NewSessionInfo::default());
    }

    #[test]
    fn conf_quoting_keeps_single_quotes_readable() {
        assert_eq!(tmux_quote("a'b"), "\"a'b\"");
        assert_eq!(tmux_quote("a b"), "'a b'");
        assert_eq!(tmux_quote("a'b$c"), "'a'\\''b$c'");
    }

    #[test]
    fn shells() {
        assert!(is_shell_command("bash"));
        assert!(is_shell_command("-zsh"));
        assert!(is_shell_command("/usr/bin/fish"));
        assert!(!is_shell_command("claude"));
        assert!(!is_shell_command("node"));
    }

    #[test]
    fn server_conf_render() {
        let o = ServerOptions {
            history_limit: 1234,
            detach_key: "C-q".into(),
            load_user_config: false,
            home: Some(PathBuf::from("/h")),
        };
        let r = o.render();
        assert!(r.contains("history-limit 1234"));
        assert!(r.contains("bind-key -n C-q detach-client"));
        // Every exited pane is kept until the status pass has recorded why
        // it ended (this used to be `remain-on-exit failed`).
        assert!(r.contains("remain-on-exit on"), "{r}");
        assert!(r.contains("set-hook -g 'pane-died[99]'"), "{r}");
        assert!(!r.contains("source-file"));
        let o = ServerOptions {
            load_user_config: true,
            ..o
        };
        assert!(o.render().contains("source-file -q /h/.tmux.conf"));
    }

    #[test]
    fn targets_are_exact() {
        assert_eq!(session_target("as-1"), "=as-1");
        assert_eq!(pane_target("as-1"), "=as-1:");
    }

    #[test]
    fn missing_binary_is_typed() {
        let t = Tmux::new(
            "/nonexistent/tmux-binary",
            "agent-swarm-unit",
            Duration::from_secs(1),
        );
        assert!(matches!(t.list_panes(), Err(TmuxError::NotFound(_))));
    }

    #[test]
    fn timeout_kills_child() {
        // A fake "tmux" that ignores its args and hangs.
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("tmux");
        std::fs::write(&fake, "#!/bin/sh\nexec sleep 30\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let t = Tmux::new(
            &fake.to_string_lossy(),
            "agent-swarm-unit",
            Duration::from_millis(300),
        );
        for _ in 0..50 {
            let start = Instant::now();
            let r = t.list_panes();
            // ETXTBSY: another test thread forked while the script was open
            // for writing; retry.
            if let Err(TmuxError::Spawn(e)) = &r {
                if e.raw_os_error() == Some(26) {
                    std::thread::sleep(Duration::from_millis(20));
                    continue;
                }
            }
            assert!(matches!(r, Err(TmuxError::Timeout { .. })), "{r:?}");
            assert!(start.elapsed() < Duration::from_secs(5));
            return;
        }
        panic!("could not exec fake tmux");
    }
}
