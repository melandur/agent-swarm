//! `host` commands: the machines of `[hosts.<name>]` as seen from here
//! (`docs/multi-machine.md` section 7.1).
//!
//! `add`, `rm`, `list`, `disconnect` and changing `groups` never reach
//! another machine (`list` only asks the local control socket). `check`
//! and viewing `groups` use the open shared connection; without one, at a
//! terminal (stdin and stderr are terminals) they open it (one key touch
//! for all calls of the command) and leave it open (it closes by itself
//! after `[ssh] idle_exit_s` without use; they say so), and elsewhere they
//! report "not connected" and never log in. `connect` opens connections
//! and, unless `--no-hold`, keeps them in use until a signal, then closes
//! the ones it opened.

use std::io::{IsTerminal, Write as _};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use serde::Serialize;
use serde_json::json;

use super::args::{HostAddArgs, HostCmd, HostConnectArgs, HostGroupsArgs};

pub mod install;
pub mod setup;
use super::output::{self, clean};
use super::print_json;
use crate::core::api::{self, GroupSelection, Snapshot};
use crate::core::config::{self, Config, HostConfig, HostGroups};
use crate::core::paths::Paths;
use crate::core::ssh::{Check, Connected, Remote, Ssh, SshError};
use crate::core::util::now_ms;

/// A clock difference larger than this is reported.
const CLOCK_NOTE_MS: i64 = 2_000;

/// Longest pause between two keep-alive checks of `host connect`.
const HOLD_PERIOD_MAX: Duration = Duration::from_secs(5);
/// Shortest pause between two keep-alive checks.
const HOLD_PERIOD_MIN: Duration = Duration::from_millis(200);

pub fn run(c: HostCmd, json: bool) -> Result<ExitCode> {
    let paths = Paths::from_env()?;
    let file = paths.config_file();
    let cfg = Config::load(&file)?;
    super::init_logging(&paths, &cfg);
    let ssh = Ssh::new(&cfg.ssh, &paths.runtime_dir);
    match c {
        HostCmd::Add(a) => add(&paths, &cfg, &a, json),
        HostCmd::Setup(a) => setup::setup(&paths, &cfg, &ssh, &a, json),
        HostCmd::Rm { name } => rm(&paths, &cfg, &ssh, &name, json),
        HostCmd::Rename { old, new } => rename(&paths, &cfg, &ssh, &old, &new, json),
        HostCmd::List => list(&cfg, &ssh, json),
        HostCmd::Check { names } => check(&cfg, &ssh, &names, json),
        HostCmd::Connect(a) => connect(&cfg, &ssh, &a, json),
        HostCmd::Disconnect { names, all } => disconnect(&cfg, &ssh, &names, all, json),
        HostCmd::Groups(a) => groups(&paths, &cfg, &ssh, &a, json),
        HostCmd::Install(a) => install::install(&paths, &cfg, &ssh, &a, json),
        HostCmd::Update(a) => install::update(&paths, &cfg, &ssh, &a, json),
    }
}

/// Whether a person is at a terminal (may be asked for a key touch).
fn at_terminal() -> bool {
    std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
}

/// The error for a name that is not in `[hosts]`.
pub fn unknown_host(cfg: &Config, name: &str) -> String {
    if cfg.hosts.is_empty() {
        format!(
            "no host named '{name}': no machines are configured (add one with \
             `agent-swarm host add <name>`)"
        )
    } else {
        let names: Vec<&str> = cfg.hosts.keys().map(String::as_str).collect();
        format!("no host named '{name}' (configured: {})", names.join(", "))
    }
}

fn remote_of(cfg: &Config, name: &str) -> Result<Remote> {
    match Remote::from_config(cfg, name) {
        Some(r) => Ok(r),
        None => bail!("{}", unknown_host(cfg, name)),
    }
}

/// The named machines, or all of them with `all` (none configured: an
/// error).
fn remotes(cfg: &Config, names: &[String], all: bool) -> Result<Vec<Remote>> {
    if all || names.is_empty() {
        if cfg.hosts.is_empty() {
            bail!("no machines are configured (add one with `agent-swarm host add <name>`)");
        }
        return Ok(cfg.hosts.iter().map(|(n, h)| Remote::new(n, h)).collect());
    }
    let mut out: Vec<Remote> = Vec::with_capacity(names.len());
    for n in names {
        if !out.iter().any(|r| &r.name == n) {
            out.push(remote_of(cfg, n)?);
        }
    }
    Ok(out)
}

/// How a group name is shown (`""` is the ungrouped sessions).
pub fn group_label(g: &str) -> String {
    if g.is_empty() {
        "(ungrouped)".to_string()
    } else {
        clean(g).into_owned()
    }
}

/// The groups shown here, in words.
pub fn selection_label(g: Option<&HostGroups>) -> String {
    match g {
        None => "not chosen yet".to_string(),
        Some(HostGroups::All) => "all".to_string(),
        Some(HostGroups::List(l)) if l.is_empty() => "none".to_string(),
        Some(HostGroups::List(l)) => l
            .iter()
            .map(|g| group_label(g))
            .collect::<Vec<_>>()
            .join(", "),
    }
}

/// The groups shown here, as JSON: `null`, `"all"` or a list.
fn selection_json(g: Option<&HostGroups>) -> serde_json::Value {
    match g {
        None => serde_json::Value::Null,
        Some(HostGroups::All) => json!("all"),
        Some(HostGroups::List(l)) => json!(l),
    }
}

// ---------------------------------------------------------------------------
// add, rm, list

fn add(paths: &Paths, cfg: &Config, a: &HostAddArgs, json: bool) -> Result<ExitCode> {
    if let Some(p) = config::host_name_problem(&a.name) {
        bail!("{p}");
    }
    if let Some(p) = cfg.this_machine_has(&a.name) {
        bail!("{p}");
    }
    if let Some(p) = a.ssh.as_deref().and_then(config::ssh_destination_problem) {
        bail!("{p}");
    }
    let d = HostConfig::default();
    let groups = if a.all_groups {
        Some(HostGroups::All)
    } else if a.groups.is_empty() {
        None
    } else {
        Some(HostGroups::List(a.groups.clone()))
    };
    let host = HostConfig {
        ssh: a.ssh.clone(),
        bin: a.bin.clone().unwrap_or(d.bin),
        groups,
        connect: a.connect.unwrap_or(d.connect),
        interval_ms: d.interval_ms,
    };
    let file = paths.config_file();
    config::add_host(&file, &paths.config_lock_file(), &a.name, &host)?;
    if json {
        print_json(&json!({
            "added": a.name,
            "ssh": host.destination(&a.name),
            "bin": host.bin,
            "groups": selection_json(host.groups.as_ref().map(config::normalize_host_groups).as_ref()),
            "connect": host.connect.as_str(),
            "config": file,
        }))?;
    } else {
        println!(
            "added host {} (ssh {}, bin {})",
            a.name,
            host.destination(&a.name),
            host.bin
        );
        println!(
            "connect with `agent-swarm host connect {0}`, then e.g. `agent-swarm -H {0} list`",
            a.name
        );
    }
    Ok(ExitCode::SUCCESS)
}

/// Close the connection to `host` before its entry goes or takes another
/// name: the connection is found by the name (its control socket is
/// `<runtime>/ssh/<name>.sock`), so afterwards no agent-swarm command could
/// close it any more. Returns whether one was open. `again` is the command
/// to run again (`rm lab`), named in the error, which says that
/// nothing was changed.
fn close_first(ssh: &Ssh, host: &Remote, again: &str) -> Result<bool> {
    let name = &host.name;
    // A control path that is refused (too long, or a character ssh would
    // misread) was never used: no connection can exist there.
    match ssh.control_path(host) {
        Err(e) => {
            log::info!("host {again}: no connection can exist ({e})");
            Ok(false)
        }
        Ok(cp) => match ssh.disconnect(host) {
            Ok(was) => Ok(was),
            // A runtime directory that is not private is refused before
            // ssh runs. With no socket file of this machine in it, nothing
            // can be open that this command could close (looking at the
            // path connects to nothing).
            Err(SshError::Runtime(e))
                if std::fs::symlink_metadata(&cp)
                    .is_err_and(|m| m.kind() == std::io::ErrorKind::NotFound) =>
            {
                log::info!("host {again}: no socket file, nothing to close ({e})");
                Ok(false)
            }
            // The error says what to do about the directory; the same
            // command again cannot help before that is done.
            Err(e @ SshError::Runtime(_)) => bail!(
                "could not close the connection to {name}: {e}; the entry was kept (fix that, \
                 then run `agent-swarm host {again}` again)"
            ),
            Err(e) => bail!(
                "could not close the connection to {name}: {e}; the entry was kept (try \
                 `agent-swarm host {again}` again)"
            ),
        },
    }
}

fn rm(paths: &Paths, cfg: &Config, ssh: &Ssh, name: &str, json: bool) -> Result<ExitCode> {
    let host = remote_of(cfg, name)?;
    let was_connected = close_first(ssh, &host, &format!("rm {name}"))?;
    if !config::remove_host(&paths.config_file(), &paths.config_lock_file(), name)? {
        bail!("{}", unknown_host(cfg, name));
    }
    let cache = paths.host_cache_file(name);
    let cache_removed = match std::fs::remove_file(&cache) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => {
            eprintln!(
                "agent-swarm: warning: could not remove {}: {e}",
                cache.display()
            );
            false
        }
    };
    if json {
        print_json(&json!({
            "removed": name,
            "disconnected": was_connected,
            "cache_removed": cache_removed,
        }))?;
    } else if was_connected {
        println!("disconnected and removed host {name}");
    } else {
        println!("removed host {name}");
    }
    Ok(ExitCode::SUCCESS)
}

/// What [`rename_machine`] did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Renamed {
    /// A connection was open (it is closed now, and found by the old name
    /// no more).
    pub was_connected: bool,
    pub cache_moved: bool,
    pub view_moved: bool,
    /// What could not be moved (the rename itself is done).
    pub warnings: Vec<String>,
}

/// Why machine `old` cannot be called `new` (`None`: it can).
pub fn rename_problem(cfg: &Config, old: &str, new: &str) -> Option<String> {
    if new == old {
        return Some(format!("host {old} is already called that"));
    }
    if let Some(p) = config::host_name_problem(new) {
        return Some(p);
    }
    if let Some(p) = cfg.this_machine_has(new) {
        return Some(p);
    }
    cfg.hosts
        .contains_key(new)
        .then(|| format!("there is already a host named '{new}'"))
}

/// Why this machine cannot be called `new` (`None`: it can).
pub fn rename_here_problem(cfg: &Config, new: &str) -> Option<String> {
    if let Some(p) = config::machine_name_problem(new) {
        return Some(p);
    }
    cfg.hosts
        .keys()
        .any(|h| h.eq_ignore_ascii_case(new))
        .then(|| format!("there is already a host named '{new}'"))
}

/// What this machine keeps under a machine's name goes to the new one: its
/// entry (`[hosts.<name>]`), its cached snapshot and the TUI's folds of
/// it. Its connection is closed first ([`close_first`]). The machine's
/// sessions and groups are kept there, in its own database: the name here
/// is not part of them. Prints nothing (the TUI calls it too).
pub fn rename_machine(
    paths: &Paths,
    cfg: &Config,
    ssh: &Ssh,
    old: &str,
    new: &str,
) -> Result<Renamed> {
    let host = remote_of(cfg, old)?;
    // Checked before the connection is closed (and again by the write,
    // under its lock): a rename that cannot be done closes nothing.
    if let Some(p) = rename_problem(cfg, old, new) {
        bail!("{p}");
    }
    let mut r = Renamed {
        was_connected: close_first(ssh, &host, &format!("rename {old} {new}"))?,
        ..Renamed::default()
    };
    config::rename_host(&paths.config_file(), &paths.config_lock_file(), old, new)?;
    r.cache_moved = move_cache(paths, old, new, &mut r.warnings);
    r.view_moved = move_view(paths, old, new, &mut r.warnings);
    Ok(r)
}

/// Call this machine `new` in the TUI's list (`[tui] machine_name`).
pub fn rename_this_machine(paths: &Paths, cfg: &Config, new: &str) -> Result<()> {
    if let Some(p) = rename_here_problem(cfg, new) {
        bail!("{p}");
    }
    config::set_machine_name(&paths.config_file(), &paths.config_lock_file(), Some(new))?;
    Ok(())
}

/// `host rename`: [`rename_machine`], or [`rename_this_machine`] when
/// `old` is this machine (`local`, or what it is called).
fn rename(
    paths: &Paths,
    cfg: &Config,
    ssh: &Ssh,
    old: &str,
    new: &str,
    json: bool,
) -> Result<ExitCode> {
    let here = old.eq_ignore_ascii_case(config::LOCAL_HOST_NAME) || old == cfg.machine_name();
    if here && !cfg.hosts.contains_key(old) {
        let was = cfg.machine_name().to_string();
        rename_this_machine(paths, cfg, new)?;
        if json {
            print_json(&json!({ "renamed": was, "to": new, "this_machine": true }))?;
        } else {
            println!("this machine is called {new} in the TUI now (was {was})");
        }
        return Ok(ExitCode::SUCCESS);
    }
    let r = rename_machine(paths, cfg, ssh, old, new)?;
    for w in &r.warnings {
        eprintln!("agent-swarm: warning: {w}");
    }
    if json {
        print_json(&json!({
            "renamed": old,
            "to": new,
            "disconnected": r.was_connected,
            "cache_moved": r.cache_moved,
            "view_moved": r.view_moved,
        }))?;
    } else if r.was_connected {
        println!("disconnected and renamed host {old} to {new}");
        println!("connect it again with `agent-swarm host connect {new}`");
    } else {
        println!("renamed host {old} to {new}");
    }
    Ok(ExitCode::SUCCESS)
}

/// Move the cached snapshot of `old` to `new`. With none of `old`, one of
/// `new` (left from a machine of that name, removed while its cache could
/// not be) is removed: another machine's sessions must not be shown under
/// this one's name. Returns whether one was moved; a failure is a warning
/// (the TUI then shows nothing of it until it connects).
fn move_cache(paths: &Paths, old: &str, new: &str, warnings: &mut Vec<String>) -> bool {
    let (from, to) = (paths.host_cache_file(old), paths.host_cache_file(new));
    match std::fs::rename(&from, &to) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            match std::fs::remove_file(&to) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => warnings.push(format!("could not remove {}: {e}", to.display())),
            }
            false
        }
        Err(e) => {
            warnings.push(format!(
                "could not move {} to {}: {e}",
                from.display(),
                to.display()
            ));
            false
        }
    }
}

/// Move the TUI's view state of `old` (its row's fold and its groups'
/// folds, in this machine's `meta` table) to `new`; with none of `old`,
/// one of `new` (left from a removed machine of that name) is dropped. No
/// database yet: nothing to move (none is created). Returns whether one
/// was moved; a failure is a warning (the folds start open).
fn move_view(paths: &Paths, old: &str, new: &str, warnings: &mut Vec<String>) -> bool {
    let db_file = paths.db_file();
    if !db_file.exists() {
        return false;
    }
    let moved = crate::core::Db::open(&db_file).and_then(|db| {
        db.move_meta(
            &crate::tui::app::view_key(old),
            &crate::tui::app::view_key(new),
        )
    });
    match moved {
        Ok(m) => m,
        Err(e) => {
            warnings.push(format!("could not move the TUI's folds of {old}: {e}"));
            false
        }
    }
}

/// One row of `host list --json`.
#[derive(Debug, Serialize)]
struct ListRow {
    name: String,
    ssh: String,
    bin: String,
    connect: &'static str,
    interval_ms: u64,
    groups: serde_json::Value,
    /// `null`: the local check failed.
    connected: Option<bool>,
    /// agent-swarm's version there, when it answered over an open
    /// connection (absent otherwise).
    #[serde(skip_serializing_if = "Option::is_none")]
    version: Option<String>,
}

fn list(cfg: &Config, ssh: &Ssh, json: bool) -> Result<ExitCode> {
    // Why a check failed, each reason once with the machines it holds for
    // (in the order met): a runtime directory that is not private fails
    // every check with the same text (and what to do about it).
    let mut check_errors: Vec<(String, Vec<&str>)> = Vec::new();
    let rows: Vec<ListRow> = cfg
        .hosts
        .iter()
        .map(|(name, h)| {
            let r = Remote::new(name, h);
            let connected = match ssh.check(&r) {
                Ok(c) => Some(c == Check::Open),
                Err(e) => {
                    log::warn!("host list: checking {name}: {e}");
                    let e = e.to_string();
                    match check_errors.iter_mut().find(|(why, _)| *why == e) {
                        Some((_, names)) => names.push(name),
                        None => check_errors.push((e, vec![name])),
                    }
                    None
                }
            };
            // Only over an open connection, briefly; quiet when it does
            // not answer.
            let version = (connected == Some(true))
                .then(|| install::remote_version(ssh, &r, install::LIST_VERSION_TIMEOUT))
                .and_then(|v| {
                    v.map_err(|e| log::debug!("host list: version of {name}: {e}"))
                        .ok()
                });
            ListRow {
                name: name.clone(),
                ssh: r.dest,
                bin: r.bin,
                connect: h.connect.as_str(),
                interval_ms: h.interval_ms,
                groups: selection_json(h.groups.as_ref()),
                connected,
                version,
            }
        })
        .collect();
    // On stderr (also with `--json`): the rows only say `unknown`.
    for (why, names) in &check_errors {
        warn(format_args!("checking {}: {why}", names.join(", ")));
    }
    if json {
        print_json(&rows)?;
        return Ok(ExitCode::SUCCESS);
    }
    if rows.is_empty() {
        println!("no hosts (add one with `agent-swarm host add <name>`)");
        return Ok(ExitCode::SUCCESS);
    }
    let cell = |s: String| (s.clone(), s);
    let table: Vec<Vec<(String, String)>> = rows
        .iter()
        .map(|r| {
            let state = match r.connected {
                Some(true) => "connected",
                Some(false) => "not connected",
                None => "unknown",
            };
            let state = match r.version.as_deref().and_then(install::version_note) {
                Some(n) => format!("{state}; {n}"),
                None => state.to_string(),
            };
            vec![
                cell(r.name.clone()),
                cell(r.ssh.clone()),
                cell(state),
                cell(r.connect.to_string()),
                cell(selection_label(cfg.hosts[&r.name].groups.as_ref())),
            ]
        })
        .collect();
    print!(
        "{}",
        output::table(&["HOST", "SSH", "STATE", "CONNECT", "GROUPS SHOWN"], &table)
    );
    Ok(ExitCode::SUCCESS)
}

// ---------------------------------------------------------------------------
// Output that must not stop a command

/// A line on stdout. A failed write (the terminal was closed: EIO; the
/// reader is gone: EPIPE) is ignored: `println!` would panic, and the
/// broken-pipe hook would end the process, before the connections of
/// `host connect` are closed.
fn say(line: impl std::fmt::Display) {
    let _ = writeln!(std::io::stdout(), "{line}");
}

/// `agent-swarm: <line>` on stderr; a failed write is ignored (see
/// [`say`]).
fn warn(line: impl std::fmt::Display) {
    let _ = writeln!(std::io::stderr(), "agent-swarm: {line}");
}

// ---------------------------------------------------------------------------
// A connection used by one command

/// Make sure `host`'s shared connection is open for this command: the open
/// one, or, when `interactive`, one opened now. Not interactive and none
/// open: [`SshError::NotConnected`] (never a login). One opened here is
/// left open, so a command that started to use it meanwhile (an attach in
/// another terminal, a `host connect`) is not cut off; it closes by itself
/// after `[ssh] idle_exit_s` without use. Unless `quiet` (`--json`), that is
/// said once on stderr.
fn use_connection(
    ssh: &Ssh,
    host: &Remote,
    interactive: bool,
    idle_exit_s: u64,
    quiet: bool,
) -> Result<(), SshError> {
    // An error of the check (no ssh program, a check that timed out) is
    // reported as it is: not "not connected", and not a login.
    if ssh.check(host)? == Check::Open {
        return Ok(());
    }
    if !interactive {
        return Err(SshError::NotConnected(host.name.clone()));
    }
    if ssh.connect(host, true)? == Connected::Opened && !quiet {
        warn(opened_note(&host.name, idle_exit_s));
    }
    Ok(())
}

/// What `host check` and `host groups` say when they opened the connection.
pub fn opened_note(name: &str, idle_exit_s: u64) -> String {
    format!(
        "opened the connection to {name}; it closes by itself after {idle_exit_s} s without \
         use (close it now with `agent-swarm host disconnect {name}`)"
    )
}

// ---------------------------------------------------------------------------
// check

/// One group of a machine, as `check` and `groups` show it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GroupRow {
    pub name: String,
    pub sessions: usize,
    pub archived: usize,
    /// Shown here.
    pub shown: bool,
}

/// That machine's groups with which are shown here, and the chosen ones
/// it does not have. Pure.
pub fn group_rows(snap: &Snapshot, chosen: Option<&HostGroups>) -> (Vec<GroupRow>, Vec<String>) {
    let sel = GroupSelection::from_config(chosen);
    let rows: Vec<GroupRow> = snap
        .all_groups
        .iter()
        .map(|g| GroupRow {
            name: g.name.clone(),
            sessions: g.sessions,
            archived: g.archived,
            shown: sel.contains(Some(&g.name)),
        })
        .collect();
    // Trimmed, as the selection and the answering machine read them. `""`
    // (the sessions without a group) is never missing: `all_groups` lists
    // it only while there are such sessions, and without any it still is
    // what it was, a choice that shows nothing right now.
    let missing = match chosen.map(config::normalize_host_groups) {
        Some(HostGroups::List(l)) => l
            .into_iter()
            .filter(|c| !c.is_empty() && !snap.all_groups.iter().any(|g| &g.name == c))
            .collect(),
        _ => Vec::new(),
    };
    (rows, missing)
}

/// Something wrong, with what to do about it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Problem {
    pub message: String,
    pub hint: Option<String>,
}

/// What `host check` found out about one machine.
#[derive(Debug, Clone, Serialize)]
pub struct CheckReport {
    pub name: String,
    pub ssh: String,
    pub bin: String,
    /// A connection was open or could be opened.
    pub reachable: bool,
    /// Its own `true` there, over the connection.
    pub rtt_ms: Option<f64>,
    pub hostname: Option<String>,
    pub version: Option<String>,
    /// Its snapshot format.
    pub proto: Option<u32>,
    /// Its clock minus this one's (estimated at the middle of the call).
    pub clock_offset_ms: Option<i64>,
    pub groups: Vec<GroupRow>,
    /// Chosen here, but not a group there.
    pub missing_groups: Vec<String>,
    pub selection: serde_json::Value,
    /// Worth knowing, not a failure.
    pub notes: Vec<String>,
    pub problems: Vec<Problem>,
    pub ok: bool,
}

impl CheckReport {
    fn new(host: &Remote, chosen: Option<&HostGroups>) -> CheckReport {
        CheckReport {
            name: host.name.clone(),
            ssh: host.dest.clone(),
            bin: host.bin.clone(),
            reachable: false,
            rtt_ms: None,
            hostname: None,
            version: None,
            proto: None,
            clock_offset_ms: None,
            groups: Vec::new(),
            missing_groups: Vec::new(),
            selection: selection_json(chosen),
            notes: Vec::new(),
            problems: Vec::new(),
            ok: false,
        }
    }

    fn problem(&mut self, e: &SshError) {
        self.problems.push(Problem {
            message: e.to_string(),
            hint: None,
        });
    }
}

/// Marks each find of [`FIND_SCRIPT`]: only marked lines count, so what a
/// login shell prints (a greeting) is never taken for a path.
pub const FOUND_MARKER: &str = "@agent-swarm-found@ ";

/// Where `check` looks for agent-swarm when `bin` is not there: its
/// `PATH`, `~/.local/bin`, `~/.cargo/bin`, `/usr/local/bin`. One line per
/// find, behind [`FOUND_MARKER`], `~/` for the home ones. Run with `sh -c`
/// (no single quote or backslash in it: it is the same in fish).
const FIND_SCRIPT: &str = "m=@agent-swarm-found@; \
     p=$(command -v agent-swarm 2>/dev/null) && [ -n \"$p\" ] && { printf \"%s %s\" \"$m\" \"$p\"; echo; }; \
     for d in .local/bin .cargo/bin; do [ -x \"$HOME/$d/agent-swarm\" ] && echo \"$m ~/$d/agent-swarm\"; done; \
     [ -x /usr/local/bin/agent-swarm ] && echo \"$m /usr/local/bin/agent-swarm\"; exit 0";

/// How far the other machine's clock (`there`, the time in its answer) is
/// ahead of this one (negative: behind), against the middle of the call
/// (`before` to `after`, this machine's times). Saturating: the time is
/// the other machine's word, and no number in it may end this command.
pub fn clock_offset_ms(there: i64, before: i64, after: i64) -> i64 {
    let mid = i128::from(before) + (i128::from(after) - i128::from(before)) / 2;
    let d = i128::from(there) - mid;
    i64::try_from(d).unwrap_or(if d < 0 { i64::MIN } else { i64::MAX })
}

/// The hint for a machine without agent-swarm at `bin`, from what
/// [`FIND_SCRIPT`] printed: only the lines with [`FOUND_MARKER`] (also
/// after text without a newline that came before it).
pub fn missing_hint(host: &str, found: &str) -> String {
    let mut seen: Vec<&str> = Vec::new();
    let finds = found
        .lines()
        .filter_map(|l| l.find(FOUND_MARKER).map(|i| &l[i + FOUND_MARKER.len()..]))
        .map(str::trim)
        .filter(|l| !l.is_empty());
    for l in finds {
        if !seen.contains(&l) {
            seen.push(l);
        }
    }
    match seen.first() {
        Some(p) => format!(
            "agent-swarm is at {} there: set `bin = {:?}` in [hosts.{host}]",
            seen.iter().map(|s| clean(s)).collect::<Vec<_>>().join(", "),
            clean(p)
        ),
        None => format!(
            "no agent-swarm on its PATH or in ~/.local/bin, ~/.cargo/bin, /usr/local/bin \
             there; install it on {host} or set `bin` in [hosts.{host}]"
        ),
    }
}

/// Check one machine (its connection must be in use).
fn check_connected(ssh: &Ssh, host: &Remote, chosen: Option<&HostGroups>, r: &mut CheckReport) {
    r.reachable = true;
    let t = Instant::now();
    match ssh.run_line(host, "true", None, None) {
        Ok(o) if o.success() => r.rtt_ms = Some(t.elapsed().as_secs_f64() * 1000.0),
        Ok(o) => {
            r.problems.push(Problem {
                message: format!(
                    "the login shell there could not run `true` (exit {:?}): {}",
                    o.code,
                    clean(&o.stderr)
                ),
                hint: Some("agent-swarm needs a POSIX-like login shell there".into()),
            });
            return;
        }
        Err(e) => {
            r.reachable = !matches!(e, SshError::NotConnected(_));
            r.problem(&e);
            return;
        }
    }
    let before = now_ms();
    let snap = api::fetch(ssh, host, &GroupSelection::Nothing);
    let after = now_ms();
    match snap {
        Ok(s) => {
            r.hostname = Some(clean(&s.host.hostname).into_owned());
            r.version = Some(clean(&s.version).into_owned());
            r.proto = Some(s.proto);
            let offset = clock_offset_ms(s.host.now_ms, before, after);
            r.clock_offset_ms = Some(offset);
            if offset.unsigned_abs() > CLOCK_NOTE_MS.unsigned_abs() {
                r.notes.push(format!(
                    "its clock is {} s {} this one",
                    offset.unsigned_abs() / 1000,
                    if offset > 0 { "ahead of" } else { "behind" }
                ));
            }
            if let Some(n) = install::version_note(&s.version) {
                r.notes.push(n);
            }
            let (rows, missing) = group_rows(&s, chosen);
            r.groups = rows;
            for m in &missing {
                r.notes.push(format!(
                    "group {} is chosen here but does not exist there",
                    group_label(m)
                ));
            }
            r.missing_groups = missing;
            if chosen.is_none() {
                r.notes.push(format!(
                    "no groups are chosen yet: `agent-swarm host groups {} --group <g>` or \
                     `--all-groups`",
                    host.name
                ));
            }
            if let Some(e) = &s.error {
                r.problems.push(Problem {
                    message: format!("agent-swarm there reports: {}", clean(e)),
                    hint: Some(format!(
                        "run `agent-swarm -H {} doctor` to see more",
                        host.name
                    )),
                });
            }
        }
        Err(e @ SshError::RemoteMissing { .. }) => {
            let found = ssh
                .run_line(
                    host,
                    &format!("sh -c {}", crate::core::ssh::remote_quote(FIND_SCRIPT)),
                    None,
                    None,
                )
                .map(|o| o.stdout)
                .unwrap_or_default();
            r.problems.push(Problem {
                message: e.to_string(),
                hint: Some(missing_hint(&host.name, &found)),
            });
        }
        Err(e) => r.problem(&e),
    }
}

fn check(cfg: &Config, ssh: &Ssh, names: &[String], json: bool) -> Result<ExitCode> {
    let hosts = remotes(cfg, names, false)?;
    let interactive = at_terminal();
    let mut reports = Vec::with_capacity(hosts.len());
    for host in &hosts {
        let chosen = cfg.hosts.get(&host.name).and_then(|h| h.groups.as_ref());
        let mut r = CheckReport::new(host, chosen);
        match use_connection(ssh, host, interactive, cfg.ssh.idle_exit_s, json) {
            Ok(()) => check_connected(ssh, host, chosen, &mut r),
            Err(e) => {
                r.reachable = false;
                r.problem(&e);
            }
        }
        r.ok = r.problems.is_empty();
        if !json {
            print!("{}", check_text(&r));
        }
        reports.push(r);
    }
    if json {
        print_json(&reports)?;
    }
    Ok(if reports.iter().all(|r| r.ok) {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// `host check`'s text for one machine.
pub fn check_text(r: &CheckReport) -> String {
    use std::fmt::Write as _;
    let mut s = String::new();
    let state = if r.ok { "ok" } else { "FAILED" };
    let _ = writeln!(s, "{} (ssh {}): {state}", r.name, r.ssh);
    if let Some(ms) = r.rtt_ms {
        let _ = writeln!(s, "  round trip    {ms:.0} ms");
    }
    if let (Some(v), Some(p)) = (&r.version, r.proto) {
        let on = r
            .hostname
            .as_deref()
            .filter(|h| !h.is_empty())
            .map(|h| format!(" on {h}"))
            .unwrap_or_default();
        let _ = writeln!(s, "  agent-swarm   {v} (snapshot format {p}){on}");
    }
    if !r.groups.is_empty() {
        let shown = r.groups.iter().filter(|g| g.shown).count();
        let _ = writeln!(
            s,
            "  groups        {shown} of {} shown here",
            r.groups.len()
        );
        for g in &r.groups {
            let _ = writeln!(s, "    {}", group_line(g));
        }
    }
    for n in &r.notes {
        let _ = writeln!(s, "  note: {n}");
    }
    for p in &r.problems {
        let _ = writeln!(s, "  problem: {}", p.message);
        if let Some(h) = &p.hint {
            let _ = writeln!(s, "    hint: {h}");
        }
    }
    s
}

/// `* herald  2 sessions (+1 archived)`: `*` when shown here.
fn group_line(g: &GroupRow) -> String {
    let mark = if g.shown { '*' } else { ' ' };
    let archived = if g.archived > 0 {
        format!(" (+{} archived)", g.archived)
    } else {
        String::new()
    };
    let n = g.sessions;
    let word = if n == 1 { "session" } else { "sessions" };
    format!("{mark} {}  {n} {word}{archived}", group_label(&g.name))
}

// ---------------------------------------------------------------------------
// connect, disconnect

/// The pause between two keep-alive checks of a held connection: at most
/// a third of `idle_exit_s` (so it never idles out), at most 5 s (so a
/// lost one is noticed soon), at least 200 ms.
pub fn hold_period(idle_exit_s: u64) -> Duration {
    Duration::from_millis(idle_exit_s.saturating_mul(1000) / 3)
        .clamp(HOLD_PERIOD_MIN, HOLD_PERIOD_MAX)
}

/// A connection `host connect` holds.
struct Held {
    host: Remote,
    /// This command opened it (only those are closed at the end).
    opened: bool,
    /// Its last check failed (said once until it answers again).
    silent: bool,
}

fn connect(cfg: &Config, ssh: &Ssh, a: &HostConnectArgs, json: bool) -> Result<ExitCode> {
    let hosts = remotes(cfg, &a.names, a.all)?;
    let stop = Arc::new(AtomicBool::new(false));
    if !a.no_hold {
        // Before connecting: a signal during the second connect still
        // closes the first one.
        for sig in [
            signal_hook::consts::SIGINT,
            signal_hook::consts::SIGTERM,
            signal_hook::consts::SIGHUP,
        ] {
            signal_hook::flag::register(sig, Arc::clone(&stop))
                .context("installing signal handlers")?;
        }
    }
    // From here on nothing may end the process before the connections it
    // opened are closed: output goes through `say`/`warn` (a closed
    // terminal or a gone reader is ignored), never `println!` or
    // `print_json`, and no `?`.
    let interactive = at_terminal();
    // The connects (only they) give up when a signal sets `stop`: a Ctrl-C
    // while one waits for another process's login ends the wait at once.
    // (An interactive opener stays in the terminal's process group and
    // gets the Ctrl-C itself.) The checks of `hold` and the `-O exit` of
    // `release` keep the plain client: with the flag set they would give
    // up at once, and the connections opened here would stay open.
    let mut connecting = ssh.clone();
    if !json {
        connecting = connecting.with_wait_note(note_waiting);
    }
    if !a.no_hold {
        connecting = connecting.with_cancel(Arc::clone(&stop));
    }
    let mut held: Vec<Held> = Vec::new();
    let mut failed: Vec<(String, String)> = Vec::new();
    // Not tried: a signal came first.
    let mut skipped: Vec<String> = Vec::new();
    for host in hosts {
        if stop.load(Ordering::SeqCst) {
            skipped.push(host.name);
            continue;
        }
        match connecting.connect(&host, interactive) {
            Ok(c) => {
                let opened = c == Connected::Opened;
                if !json {
                    if opened {
                        say(format_args!("connected to {}", host.name));
                    } else {
                        say(format_args!("{} was already connected", host.name));
                    }
                }
                held.push(Held {
                    host,
                    opened,
                    silent: false,
                });
            }
            // Stopped by a signal while it waited: as when the signal came
            // before it.
            Err(SshError::Cancelled { .. }) => skipped.push(host.name),
            Err(e) => {
                if !json {
                    warn(&e);
                }
                failed.push((host.name.clone(), e.to_string()));
            }
        }
    }
    if !skipped.is_empty() && !json {
        warn(format_args!(
            "not tried (stopped by a signal): {}",
            skipped.join(", ")
        ));
    }
    if json {
        let v = json!({
            "connected": held.iter().map(|h| json!({"host": h.host.name, "opened": h.opened})).collect::<Vec<_>>(),
            "failed": failed.iter().map(|(h, e)| json!({"host": h, "error": e})).collect::<Vec<_>>(),
            "skipped": skipped,
            "holding": !a.no_hold && !held.is_empty() && !stop.load(Ordering::SeqCst),
        });
        match serde_json::to_string_pretty(&v) {
            Ok(text) => say(text),
            Err(e) => warn(format_args!("writing JSON: {e}")),
        }
    }
    let code = |ok: bool| {
        if ok {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        }
    };
    // Not everything asked for was done when one failed or was not tried.
    let all_done = failed.is_empty() && skipped.is_empty();
    if a.no_hold || held.is_empty() {
        return Ok(code(all_done && !held.is_empty()));
    }
    let lost = hold(
        ssh,
        &mut held,
        &stop,
        hold_period(cfg.ssh.idle_exit_s),
        json,
    );
    // Close first, print afterwards: nothing printed can keep one open.
    let results = release(ssh, &held);
    // A connection opened here that may still be open is a failure (as in
    // `host rm`): the command did not end what it started.
    let mut unclosed = false;
    for (h, r) in held.iter().zip(&results) {
        match r {
            Some(Ok(_)) if !json => say(format_args!("closed {}", h.host.name)),
            Some(Ok(_)) => {}
            Some(Err(e)) => {
                unclosed = true;
                warn(format_args!("closing {}: {e}", h.host.name));
            }
            None if !json => say(format_args!(
                "left {} open (it was open before)",
                h.host.name
            )),
            None => {}
        }
    }
    Ok(code(all_done && !lost && !unclosed))
}

/// Said when a connect of `host connect` has to wait for another login.
fn note_waiting(host: &Remote) {
    warn(format_args!(
        "{}: waiting for another login to finish (a key touch in another terminal or in the \
         TUI?); Ctrl-C stops waiting",
        host.name
    ));
}

/// Keep `held` in use until `stop` is set or none is left. A connection
/// that is gone (its check says closed or stale) is reported and dropped
/// from `held`; one whose check fails (killed, timed out) is kept (it may
/// well be open: it is closed at the end) and said once. Returns whether
/// one was lost.
fn hold(ssh: &Ssh, held: &mut Vec<Held>, stop: &AtomicBool, period: Duration, json: bool) -> bool {
    if !json && !stop.load(Ordering::SeqCst) {
        let names: Vec<&str> = held.iter().map(|h| h.host.name.as_str()).collect();
        say(format_args!(
            "keeping {} open; Ctrl-C closes the connections opened here",
            names.join(", ")
        ));
    }
    let slice = Duration::from_millis(50);
    let mut lost = false;
    loop {
        let until = Instant::now() + period;
        while Instant::now() < until {
            if stop.load(Ordering::SeqCst) {
                return lost;
            }
            std::thread::sleep(slice.min(until.saturating_duration_since(Instant::now())));
        }
        if stop.load(Ordering::SeqCst) {
            return lost;
        }
        held.retain_mut(|h| {
            // A check counts as a use: the idle countdown restarts.
            match ssh.check(&h.host) {
                Ok(Check::Open) => {
                    if h.silent {
                        h.silent = false;
                        log::info!("host connect: {} answers again", h.host.name);
                    }
                    true
                }
                Ok(Check::Closed | Check::Stale) => {
                    log::warn!("host connect: the connection to {} was lost", h.host.name);
                    warn(format_args!("the connection to {} was lost", h.host.name));
                    lost = true;
                    false
                }
                Err(e) => {
                    if !h.silent {
                        h.silent = true;
                        log::warn!("host connect: checking {}: {e}", h.host.name);
                        warn(format_args!(
                            "the connection to {} does not answer a check ({e}); still \
                             holding it",
                            h.host.name
                        ));
                    }
                    true
                }
            }
        });
        if held.is_empty() {
            warn("no connection left");
            return lost;
        }
    }
}

/// Close the connections this command opened; leave the others open. One
/// result per entry of `held`: `None` for one left open.
fn release(ssh: &Ssh, held: &[Held]) -> Vec<Option<Result<bool, SshError>>> {
    held.iter()
        .map(|h| h.opened.then(|| ssh.disconnect(&h.host)))
        .collect()
}

fn disconnect(
    cfg: &Config,
    ssh: &Ssh,
    names: &[String],
    all: bool,
    json: bool,
) -> Result<ExitCode> {
    let hosts = remotes(cfg, names, all)?;
    let mut rows = Vec::with_capacity(hosts.len());
    let mut ok = true;
    for h in &hosts {
        match ssh.disconnect(h) {
            Ok(was) => {
                if !json {
                    if was {
                        println!("disconnected {}", h.name);
                    } else {
                        println!("{} was not connected", h.name);
                    }
                }
                rows.push(json!({"host": h.name, "was_connected": was, "error": null}));
            }
            Err(e) => {
                ok = false;
                if !json {
                    eprintln!("agent-swarm: {e}");
                }
                rows.push(json!({"host": h.name, "was_connected": null, "error": e.to_string()}));
            }
        }
    }
    if json {
        print_json(&rows)?;
    }
    Ok(if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

// ---------------------------------------------------------------------------
// groups

/// The selection after `host groups <name>` with options. `set`: the
/// `--group`/`--all-groups` given (they replace the current one); then
/// `add` and `remove`. Pure.
pub fn change_selection(
    current: Option<&HostGroups>,
    set: Option<HostGroups>,
    add: &[String],
    remove: &[String],
) -> std::result::Result<HostGroups, String> {
    let base = set.or_else(|| current.cloned());
    let out = match base {
        None if !remove.is_empty() && add.is_empty() => {
            return Err(
                "no groups are chosen yet; choose with --group <g>, --add <g> or --all-groups"
                    .into(),
            );
        }
        None => HostGroups::List(Vec::new()),
        Some(HostGroups::All) if !remove.is_empty() => {
            return Err(
                "every group is shown (\"all\"); to leave one out, list the groups to show \
                 with --group"
                    .into(),
            );
        }
        Some(g) => g,
    };
    Ok(match out {
        HostGroups::All => HostGroups::All,
        HostGroups::List(mut l) => {
            for g in add {
                let g = g.trim();
                if !l.iter().any(|x| x.trim() == g) {
                    l.push(g.to_string());
                }
            }
            l.retain(|x| !remove.iter().any(|r| r.trim() == x.trim()));
            config::normalize_host_groups(&HostGroups::List(l))
        }
    })
}

fn groups(
    paths: &Paths,
    cfg: &Config,
    ssh: &Ssh,
    a: &HostGroupsArgs,
    json: bool,
) -> Result<ExitCode> {
    let host = remote_of(cfg, &a.name)?;
    let current = cfg.hosts.get(&a.name).and_then(|h| h.groups.as_ref());
    let changes = a.all_groups || !a.groups.is_empty() || !a.add.is_empty() || !a.remove.is_empty();
    if changes {
        let set = if a.all_groups {
            Some(HostGroups::All)
        } else if a.groups.is_empty() {
            None
        } else {
            Some(HostGroups::List(a.groups.clone()))
        };
        let new = change_selection(current, set, &a.add, &a.remove).map_err(anyhow::Error::msg)?;
        config::set_host_groups(
            &paths.config_file(),
            &paths.config_lock_file(),
            &a.name,
            Some(&new),
        )?;
        let new = config::normalize_host_groups(&new);
        if json {
            print_json(&json!({"host": a.name, "groups": selection_json(Some(&new))}))?;
        } else {
            println!("{}: showing {}", a.name, selection_label(Some(&new)));
        }
        return Ok(ExitCode::SUCCESS);
    }
    let fetched = use_connection(ssh, &host, at_terminal(), cfg.ssh.idle_exit_s, json)
        .and_then(|()| api::fetch(ssh, &host, &GroupSelection::Nothing));
    let (rows, missing, error) = match &fetched {
        Ok(s) => {
            let (rows, missing) = group_rows(s, current);
            (
                Some(rows),
                missing,
                s.error.as_ref().map(|e| clean(e).into_owned()),
            )
        }
        Err(e) => (None, Vec::new(), Some(e.to_string())),
    };
    if json {
        print_json(&json!({
            "host": a.name,
            "selection": selection_json(current),
            "groups": rows,
            "missing": missing,
            "error": error,
        }))?;
    } else {
        println!("{}: showing {}", a.name, selection_label(current));
        if let Some(rows) = &rows {
            if rows.is_empty() {
                println!("  it has no sessions and no groups");
            }
            for g in rows {
                println!("  {}", group_line(g));
            }
        }
        for m in &missing {
            println!(
                "  note: group {} is chosen here but does not exist there",
                group_label(m)
            );
        }
        if let Some(e) = &error {
            eprintln!("agent-swarm: {e}");
        }
    }
    Ok(if fetched.is_ok() && error.is_none() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

#[cfg(test)]
mod tests;
