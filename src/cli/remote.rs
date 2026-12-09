//! `-H/--host <name>`: run a command on another machine
//! (`docs/multi-machine.md` section 7.2).
//!
//! The split is clap's, not a hand-made one: [`PreCli`] knows only the
//! top-level options and takes everything from the subcommand on verbatim.
//! That part goes to the other machine's agent-swarm unchanged (its own
//! parser decides), behind the top-level options given here (`--json`,
//! `-g`). Without `-H` nothing here runs: [`pre_parse`] returns `None` and
//! the normal parser decides exactly as before.
//!
//! What this side changes: `--message-file <file>` of `launch` and
//! `session send` names a file here, which is read here and sent on stdin
//! as `--message-file -`; `session attach` and a `recover` that will ask
//! get a terminal (`-tt`) when this one has one; an attach falls back to
//! `TERM=xterm-256color` there when that machine has no terminfo entry for
//! this `TERM`; ssh gets this process's stdin only when the remote command
//! reads it or a terminal is requested ([`reads_stdin`]). The remote command runs under `sh -c '"$@"; exit $?'`, so a
//! remote command ended by a signal exits 128 + the signal there (ssh
//! itself would report 255) and any POSIX-like login shell, fish included,
//! only has to start `sh`.
//!
//! Exit status: the remote command's own; 255 when the machine could not
//! be reached (no open connection without a terminal, ssh's own failure);
//! 2 for a command line refused here; 1 for a local error (no such host,
//! the message file cannot be read).

use std::ffi::OsString;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{ExitCode, ExitStatus, Stdio};

use clap::Parser;

use super::args::{Cli, Cmd, PreCli, SessionCmd};
use crate::core::config::Config;
use crate::core::paths::Paths;
use crate::core::ssh::{self, Remote, Ssh};

/// A command line with `-H`, split by [`PreCli`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Forward {
    pub host: String,
    pub json: bool,
    pub group: Option<String>,
    /// `--help` / `--version` before the subcommand: the other machine's.
    pub help: bool,
    pub version: bool,
    /// Everything from the subcommand on, verbatim.
    pub rest: Vec<OsString>,
}

impl Forward {
    /// The top-level options given here, for the other machine: they go
    /// in front of the subcommand.
    pub fn prefix(&self) -> Vec<String> {
        let mut p = Vec::new();
        if self.json {
            p.push("--json".to_string());
        }
        if let Some(g) = &self.group {
            p.push("-g".to_string());
            p.push(g.clone());
        }
        if self.help {
            p.push("--help".to_string());
        }
        if self.version {
            p.push("--version".to_string());
        }
        p
    }
}

/// Split `raw` (the whole command line, program name first) when it has
/// `-H` before the subcommand. `None`: no `-H` there, or the top-level
/// options do not parse; the normal parser decides. `hook` is never
/// looked at (a hook must never fail Claude).
pub fn pre_parse(raw: &[OsString]) -> Option<Forward> {
    if raw.get(1).is_some_and(|a| a == "hook") {
        return None;
    }
    let p = PreCli::try_parse_from(raw).ok()?;
    Some(Forward {
        host: p.host?,
        json: p.json,
        group: p.group,
        help: p.help,
        version: p.version,
        rest: p.rest,
    })
}

/// Why a command line is not run, and with which exit status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stop {
    /// Refused here (exit 2, like a usage error).
    Usage(String),
    /// A local error (exit 1).
    Local(String),
    /// The machine could not be reached (exit 255, like ssh).
    Unreached(String),
}

impl Stop {
    fn code(&self) -> u8 {
        match self {
            Stop::Usage(_) => 2,
            Stop::Local(_) => 1,
            Stop::Unreached(_) => 255,
        }
    }

    fn message(&self) -> &str {
        match self {
            Stop::Usage(m) | Stop::Local(m) | Stop::Unreached(m) => m,
        }
    }
}

/// Commands refused with `-H`, and why.
const REFUSED: [(&str, &str); 4] = [
    (
        "host",
        "`host` commands are about the machines seen from here; run them here",
    ),
    (
        "completion",
        "completions are for the shell here; run `agent-swarm completion` here",
    ),
    ("hook", "`hook` is for Claude Code on its own machine"),
    (
        "api",
        "`api` is what this side asks the other machine itself",
    ),
];

/// What the other machine is asked to run: whether the subcommand is
/// allowed with `-H`. `rest` is everything from the subcommand on;
/// `help_or_version`: `--help` or `--version` came before it (then the
/// other machine prints that, and no subcommand is fine).
pub fn check_rest(host: &str, rest: &[String], help_or_version: bool) -> Result<(), Stop> {
    let Some(first) = rest.first() else {
        if help_or_version {
            return Ok(());
        }
        return Err(Stop::Usage(format!(
            "-H needs a command, e.g. `agent-swarm -H {host} list` (the TUI, \
             `agent-swarm` without -H, shows the machines of [hosts] itself)"
        )));
    };
    if first.starts_with('-') && first != "-" {
        return Err(Stop::Usage(format!(
            "unexpected option '{first}' before the command; with -H only --json and -g \
             come before it (e.g. `agent-swarm -H {host} list --all`)"
        )));
    }
    if let Some((_, why)) = REFUSED.iter().find(|(c, _)| c == first) {
        return Err(Stop::Usage(format!("{first} cannot run with -H: {why}")));
    }
    Ok(())
}

/// What kind of terminal the remote command wants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wants {
    /// No terminal: output stays clean and binary-safe.
    Nothing,
    /// `session attach`: a terminal, and a `TERM` that machine knows.
    Attach,
    /// A `recover` that will ask (no `--yes`, no `--dry-run`).
    Prompt,
}

/// Parse `rest` with this version's parser.
fn parse(rest: &[String]) -> Result<Cli, clap::Error> {
    Cli::try_parse_from(std::iter::once("agent-swarm".to_string()).chain(rest.iter().cloned()))
}

/// Whether `rest` asks for a terminal. Decided by this version's parser;
/// a command line it does not understand (a newer agent-swarm there) by
/// its leading words.
pub fn wants(rest: &[String]) -> Wants {
    match parse(rest) {
        Ok(cli) => match cli.command {
            Some(Cmd::Session(SessionCmd::Attach { .. })) => Wants::Attach,
            Some(Cmd::Recover(a)) if !a.yes && !a.dry_run => Wants::Prompt,
            _ => Wants::Nothing,
        },
        Err(_) => {
            let w = |i: usize| rest.get(i).map(String::as_str);
            match (w(0), w(1)) {
                (Some("session"), Some("attach")) => Wants::Attach,
                (Some("recover"), _)
                    if !rest
                        .iter()
                        .any(|a| a == "-y" || a == "--yes" || a == "--dry-run") =>
                {
                    Wants::Prompt
                }
                _ => Wants::Nothing,
            }
        }
    }
}

/// The `--message-file` of `launch` or `session send` in `rest` (not `-`).
fn message_file_of(rest: &[String]) -> Option<PathBuf> {
    let cli = parse(rest).ok()?;
    match cli.command? {
        Cmd::Launch(l) => l.message_file,
        Cmd::Session(SessionCmd::Send { message_file, .. }) => message_file,
        _ => None,
    }
    .filter(|p| p != Path::new("-"))
}

/// Whether the remote command reads this process's stdin, so ssh must be
/// given it: `--message-file -` of `launch` or `session send` (this
/// version's parser decides), or, for a command line it does not parse (a
/// newer agent-swarm there may read stdin), a word that is `-` or ends in
/// `=-`. Otherwise ssh gets no stdin: it reads and forwards its stdin
/// whether or not the remote command does, and would take lines meant for
/// the next command of a `while read` loop.
pub fn reads_stdin(rest: &[String]) -> bool {
    match parse(rest) {
        Ok(cli) => {
            let file = match cli.command {
                Some(Cmd::Launch(l)) => l.message_file,
                Some(Cmd::Session(SessionCmd::Send { message_file, .. })) => message_file,
                _ => None,
            };
            file.as_deref() == Some(Path::new("-"))
        }
        Err(_) => rest.iter().any(|a| a == "-" || a.ends_with("=-")),
    }
}

/// Stands for the file name while finding which word holds it.
const SENTINEL: &str = "\u{1}agent-swarm-message-file\u{1}";

/// `--message-file <file>` in `rest`, when it names a file (not `-`): the
/// file and `rest` with that value replaced by `-`. Which word holds the
/// value is found with the real parser (replacing a word that ends with
/// the file name must change what it parses as the message file), so a
/// message or title that happens to read `--message-file` or the file
/// name is never taken for it. `None`: no such option, or a command line
/// this version does not parse (passed on unchanged).
pub fn message_file_rewrite(rest: &[String]) -> Option<(PathBuf, Vec<String>)> {
    let file = message_file_of(rest)?;
    let name = file.to_str()?.to_string();
    for (i, word) in rest.iter().enumerate() {
        let Some(head) = word.strip_suffix(name.as_str()) else {
            continue;
        };
        let mut probe = rest.to_vec();
        probe[i] = format!("{head}{SENTINEL}");
        if message_file_of(&probe).as_deref() == Some(Path::new(SENTINEL)) {
            let mut out = rest.to_vec();
            out[i] = format!("{head}-");
            return Some((file, out));
        }
    }
    None
}

/// Runs the remote command and passes its exit status on: `"$@"; exit $?`
/// keeps the shell from replacing itself with the command, so a command
/// ended by a signal is reported as 128 + the signal (not as ssh's 255).
const RUN_SCRIPT: &str = "\"$@\"; exit $?";

/// [`RUN_SCRIPT`] for an attach: a `TERM` that machine has no terminfo
/// entry for (or no `infocmp` at all) becomes `xterm-256color`.
const ATTACH_SCRIPT: &str =
    "infocmp \"$TERM\" >/dev/null 2>&1 || export TERM=xterm-256color; \"$@\"; exit $?";

/// The remote shell command line: agent-swarm at `bin` with `args`, under
/// a small `sh -c` wrapper (so the login shell only has to start `sh`).
pub fn remote_line(bin: &str, args: &[String], attach: bool) -> String {
    let script = if attach { ATTACH_SCRIPT } else { RUN_SCRIPT };
    format!(
        "sh -c {} agent-swarm {}",
        ssh::remote_quote(script),
        ssh::remote_command(bin, args)
    )
}

/// The remote command line that attaches to session `id` there with a
/// terminal, never starting it (the TUI's attach to another machine's
/// session).
pub fn attach_line(bin: &str, id: &str) -> String {
    let args: Vec<String> = ["session", "attach", "--no-start", "--", id]
        .iter()
        .map(|s| s.to_string())
        .collect();
    remote_line(bin, &args, true)
}

/// The line `api standby` prints once it waits for the session to attach
/// to (after whatever a login shell printed).
pub const STANDBY_MARKER: &str = "@agent-swarm-standby@ ready";

/// `api standby`'s exit status when it did not attach and the attach is
/// to be made the usual way: another agent-swarm is at its path by now,
/// or it had waited for [`STANDBY_IDLE`] and was just ending.
pub const STANDBY_REPLACED: u8 = 75;

/// How long `api standby` waits for a session before it ends by itself
/// (the TUI makes the next one). It bounds what stays behind of a TUI
/// that died without ending its standby: that client has a terminal of
/// its own, which no hangup of the real one reaches.
pub const STANDBY_IDLE: std::time::Duration = std::time::Duration::from_secs(600);

/// The remote command line of a standby (`tui::standby`): `api standby`
/// with a terminal, under the same wrapper as an attach.
pub fn standby_line(bin: &str) -> String {
    let args = vec!["api".to_string(), "standby".to_string()];
    remote_line(bin, &args, true)
}

/// The exit status this process ends with for ssh's: its code, or 128 +
/// the signal that ended it.
pub fn exit_code(status: ExitStatus) -> u8 {
    use std::os::unix::process::ExitStatusExt;
    match (status.code(), status.signal()) {
        (Some(c), _) => u8::try_from(c).unwrap_or(255),
        (None, Some(sig)) => u8::try_from(128 + sig).unwrap_or(255),
        (None, None) => 255,
    }
}

/// What runs on the other machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    /// The remote agent-swarm's arguments (top-level options first).
    pub args: Vec<String>,
    pub wants: Wants,
    /// A local file whose content goes to the remote command's stdin.
    pub stdin_file: Option<PathBuf>,
    /// The remote command reads this process's stdin ([`reads_stdin`]).
    pub reads_stdin: bool,
}

/// Decide what runs there (pure: no file is read, nothing is run).
pub fn plan(fwd: &Forward) -> Result<Plan, Stop> {
    let mut rest = Vec::with_capacity(fwd.rest.len());
    for a in &fwd.rest {
        match a.to_str() {
            Some(s) => rest.push(s.to_string()),
            None => {
                return Err(Stop::Usage(format!(
                    "with -H every argument must be valid UTF-8, not {a:?}"
                )));
            }
        }
    }
    let help_or_version = fwd.help || fwd.version;
    check_rest(&fwd.host, &rest, help_or_version)?;
    // (with --help or --version first, the other machine only prints that)
    let wants = if help_or_version {
        Wants::Nothing
    } else {
        wants(&rest)
    };
    let (stdin_file, rest) = match message_file_rewrite(&rest).filter(|_| !help_or_version) {
        Some((file, rewritten)) => (Some(file), rewritten),
        None => (None, rest),
    };
    let reads_stdin = stdin_file.is_none() && !help_or_version && reads_stdin(&rest);
    let mut args = fwd.prefix();
    args.extend(rest);
    Ok(Plan {
        args,
        wants,
        stdin_file,
        reads_stdin,
    })
}

/// Entry point for a command line with `-H` (from [`super::main`]).
pub fn main(fwd: Forward) -> ExitCode {
    match run(&fwd) {
        Ok(code) => ExitCode::from(code),
        Err(stop) => {
            log::warn!("-H {}: {}", fwd.host, stop.message());
            log::logger().flush();
            eprintln!("agent-swarm: {}", stop.message());
            ExitCode::from(stop.code())
        }
    }
}

fn run(fwd: &Forward) -> Result<u8, Stop> {
    let plan = plan(fwd)?;
    let paths = Paths::from_env().map_err(|e| Stop::Local(format!("{e:#}")))?;
    let config = Config::load(&paths.config_file()).map_err(|e| Stop::Local(format!("{e:#}")))?;
    super::init_logging(&paths, &config);
    let Some(host) = Remote::from_config(&config, &fwd.host) else {
        return Err(Stop::Local(super::host::unknown_host(&config, &fwd.host)));
    };
    let input = match &plan.stdin_file {
        Some(f) => Some(
            std::fs::read_to_string(f)
                .map_err(|e| Stop::Local(format!("reading {}: {e}", f.display())))?,
        ),
        None => None,
    };
    let tty = plan.wants != Wants::Nothing
        && std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal();
    let line = remote_line(&host.bin, &plan.args, plan.wants == Wants::Attach && tty);
    let ssh = Ssh::new(&config.ssh, &paths.runtime_dir);
    log::debug!("-H {}: {}", host.name, plan.args.join(" "));
    let mut cmd = ssh
        .foreground_command(&host, &line, tty)
        .map_err(|e| Stop::Unreached(e.to_string()))?;
    let spawn_err = |e: std::io::Error| {
        Stop::Unreached(if e.kind() == std::io::ErrorKind::NotFound {
            ssh::SshError::NotFound(ssh.binary().to_string()).to_string()
        } else {
            format!("failed to run ssh: {e}")
        })
    };
    let status = match input {
        None => {
            // ssh forwards whatever it reads from its stdin: only a command
            // that reads it (or a terminal) gets it.
            if !tty && !plan.reads_stdin {
                cmd.stdin(Stdio::null());
            }
            cmd.status().map_err(spawn_err)?
        }
        Some(text) => {
            let mut child = cmd.stdin(Stdio::piped()).spawn().map_err(spawn_err)?;
            if let Some(mut pipe) = child.stdin.take() {
                // Not joined: the remote command may stop reading early (it
                // failed; its exit status says what happened), and the
                // writer then ends with the pipe.
                std::thread::spawn(move || {
                    let _ = pipe.write_all(text.as_bytes());
                });
            }
            child
                .wait()
                .map_err(|e| Stop::Unreached(format!("waiting for ssh: {e}")))?
        }
    };
    Ok(exit_code(status))
}

#[cfg(test)]
mod tests;
