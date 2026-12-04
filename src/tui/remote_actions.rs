//! Carrying out a TUI [`Action`] on another machine
//! (`docs/multi-machine.md` section 8.2).
//!
//! What `runtime::perform_with` does on this machine through the core API,
//! [`perform`] does on another one: it runs the matching command of the
//! agent-swarm there with `--json`, over the open shared connection only
//! ([`Ssh::run`] never logs in), and turns its answer into the same
//! [`ActionOk`] the local path gives, or an [`ActionFailed`] that says
//! whether it may have been carried out all the same.
//!
//! * **One command per action.** Each action is exactly one command there
//!   (recover: a dry run that changes nothing, then the run), so a lost
//!   connection never leaves an action half done on this side's account.
//!   Partial successes that the local path reports as a warning (created
//!   but not started, forked but not started, recover with failures) come
//!   back as JSON with a non-zero exit status and are read the same way.
//! * **Arguments are data.** Every value is one word of the remote command
//!   line ([`crate::core::ssh::remote_command`] quotes it); positionals come
//!   after `--`, option values in the `--option=value` form, so a title,
//!   group or path that starts with `-` is never read as an option.
//! * **Time limits** follow what the command does there ([`plan`]): a
//!   database change gets `[ssh] command_timeout_ms`, a status pass and a
//!   start add their allowances, recover adds one start, verification and
//!   pause per session it restarts.
//!   Recover restarts at most [`MAX_REMOTE_RECOVER`] sessions per call,
//!   so its time limit is bounded whatever the other machine answers.
//! * **Results.** The JSON is the last value on stdout (text a login shell
//!   prints before it is skipped), read only up to [`MAX_ANSWER_BYTES`]
//!   ([`MAX_RECOVER_ANSWER_BYTES`] for recover). A failure there is that
//!   machine's own `agent-swarm: …` line, with every control character
//!   written out, cut to [`MAX_MESSAGE_CHARS`] and prefixed with the
//!   machine's name.
//! * **Done, but not known to be.** A command that exited 0 was carried
//!   out there, also when its answer cannot be read: a warning that says
//!   so, never an error that reads as "nothing happened". A call that was
//!   sent and then failed in a way that does not prove the command never
//!   ran (the time limit, the connection lost, see [`never_ran`]; an exit
//!   status that is not a refusal, see [`refused`]) says that it may have
//!   been carried out, so the user looks before repeating it (a second
//!   session, fork or restart). So does an exit 1 of `launch` or a started
//!   fork whose stdout starts an answer that cannot be read (a session may
//!   have been created; a refusal prints no answer, so a shell's greeting
//!   alone is not one), and an exit 1 of recover without a report
//!   (sessions may have been restarted). Exactly these
//!   failures are [`ActionFailed::maybe_done`]; every other one is
//!   [`ActionFailed::not_done`].

use std::time::Duration;

use serde_json::Value;

use crate::core::api::GroupSelection;
use crate::core::recover::{self, Outcome, RecoverOptions, RecoverReport};
use crate::core::ssh::{Check, Output, Remote, Ssh, SshError};
use crate::core::util::short_id;
use crate::tui::app::{Action, ActionFailed, ActionOk, AddRequest, ForkRequest};

/// Extra time for a status pass there: its tmux calls run under that
/// machine's `[tmux] command_timeout_ms` (5 s by default).
pub const PASS_ALLOWANCE: Duration = Duration::from_secs(10);

/// Extra time for starting one session there: the wait for a leftover
/// process of the same conversation (5 s), the tmux server's systemd scope
/// (5 s), the pane's oomd protection (3 s) and the tmux calls.
pub const START_ALLOWANCE: Duration = Duration::from_secs(20);

/// Most characters of a message from the other machine kept in an error
/// (then `…`).
pub const MAX_MESSAGE_CHARS: usize = 300;

/// Most characters of a title or group name from the other machine kept in
/// a message (then `…`); titles there are at most 200 characters.
const MAX_NAME_CHARS: usize = 200;

/// How much of an unreadable answer an error quotes.
const QUOTE_CHARS: usize = 120;

/// Most sessions one recover on another machine restarts (its `--limit`).
/// Its time limit is [`recover_limit`] of this many at most: with the
/// default pause and verification window `[ssh] command_timeout_ms` +
/// 10 s + 50 × 42 s, that is 2110 s (35 min 10 s) plus the command
/// timeout. More waiting there: the result says how many are left, and
/// recover can be repeated.
pub const MAX_REMOTE_RECOVER: usize = 50;

/// Largest answer of an action's command read (a session object, or
/// `launch`'s with it): titles, paths and details are bounded there, so a
/// real answer is a few KiB; anything larger is unreadable.
pub const MAX_ANSWER_BYTES: usize = 1 << 20;

/// Largest recover report read: one item of at most a few hundred bytes
/// per session there (ten thousands of them fit).
pub const MAX_RECOVER_ANSWER_BYTES: usize = 4 << 20;

/// How many lines starting with `{` or `[`, from the end, an answer is
/// looked for at (see [`json_answer`]).
const MAX_ANSWER_STARTS: usize = 4;

/// One command to run there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call {
    /// The arguments of the agent-swarm there (`--json` first).
    pub args: Vec<String>,
    /// Its hard time limit.
    pub timeout: Duration,
    /// Said on the status line before a long call starts.
    pub progress: Option<String>,
}

/// What [`perform`] does for an action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    /// Run this command and read its answer.
    Run(Call),
    /// Recover within these groups (`-g` each; `""` is the ungrouped
    /// sessions; empty: every group).
    Recover(Vec<String>),
    /// Nothing to send; this is the result.
    Done(ActionOk),
    /// Not sent; this is the error.
    Refused(String),
}

fn message(m: String) -> ActionOk {
    ActionOk {
        message: Some(m),
        ..ActionOk::default()
    }
}

fn json_args(words: &[&str]) -> Vec<String> {
    std::iter::once("--json")
        .chain(words.iter().copied())
        .map(str::to_string)
        .collect()
}

/// The time limit of a command that changes the database only.
fn quick(base: Duration) -> Duration {
    base
}

/// … that runs a status pass first (stop, delete).
fn with_pass(base: Duration) -> Duration {
    base + PASS_ALLOWANCE
}

/// … that starts a session (its own status pass included).
fn with_start(base: Duration) -> Duration {
    base + PASS_ALLOWANCE + START_ALLOWANCE
}

/// The time limit of `recover` restarting `n` sessions: its status pass,
/// then per session the pause before it, its start and its verification
/// (status passes until it proves to be up, or the window ends).
pub fn recover_limit(base: Duration, n: usize, opts: &RecoverOptions) -> Duration {
    let per = opts.spacing + START_ALLOWANCE + opts.verify + PASS_ALLOWANCE;
    let n = u32::try_from(n).unwrap_or(u32::MAX);
    base + PASS_ALLOWANCE + per.saturating_mul(n)
}

/// `--title=`/`--group=`/... options of `add` and `launch`.
fn add_options(r: &AddRequest) -> Vec<String> {
    let mut a = Vec::new();
    if let Some(t) = &r.title {
        a.push(format!("--title={t}"));
    }
    if let Some(g) = &r.group {
        a.push(format!("--group={g}"));
    }
    a.push(format!("--tool={}", r.tool));
    if let Some(acc) = &r.account {
        a.push(format!("--account={acc}"));
    }
    // Like the local path: no parent unless one is given (never the
    // session the command happens to run in there).
    match &r.parent {
        Some(p) => a.push(format!("--parent={p}")),
        None => a.push("--no-parent".into()),
    }
    a
}

fn blank(s: &str) -> bool {
    s.trim().is_empty()
}

/// What `action` becomes on `host`. `shown` is the viewer's selection of
/// that machine's groups (recover stays within it); `base` is `[ssh]
/// command_timeout_ms`.
pub fn plan(action: &Action, shown: &GroupSelection, host: &str, base: Duration) -> Plan {
    let run = |words: Vec<String>, timeout: Duration, progress: Option<String>| {
        Plan::Run(Call {
            args: words,
            timeout,
            progress,
        })
    };
    let starting = |id: &str| Some(format!("{host}: starting {}…", short_id(id)));
    match action {
        Action::Start(id) | Action::StartThenAttach(id) => run(
            json_args(&["session", "start", "--", id]),
            with_start(base),
            starting(id),
        ),
        Action::Stop(id) => run(
            json_args(&["session", "stop", "--", id]),
            with_pass(base),
            None,
        ),
        // A status pass, the kill, then a start (with its own pass).
        Action::Restart(id) => run(
            json_args(&["session", "restart", "--", id]),
            with_start(base) + PASS_ALLOWANCE,
            Some(format!("{host}: restarting {}…", short_id(id))),
        ),
        Action::Delete(id) => run(
            json_args(&["rm", "--force", "--", id]),
            with_pass(base),
            None,
        ),
        Action::Ack(id) => run(json_args(&["session", "ack", "--", id]), quick(base), None),
        Action::Rename { id, title } => {
            run(json_args(&["rename", "--", id, title]), quick(base), None)
        }
        Action::Move { id, group } => match group {
            // `group move <id> ""` ungroups there; here it is an invalid
            // name, as the core API answers it.
            Some(g) if blank(g) => Plan::Refused(format!("{host}: group name must not be empty")),
            Some(g) => run(
                json_args(&["group", "move", "--", id, g]),
                quick(base),
                None,
            ),
            None => run(json_args(&["group", "move", "--", id]), quick(base), None),
        },
        Action::Add(r) => {
            let mut a = json_args(&[if r.start { "launch" } else { "add" }]);
            a.extend(add_options(r));
            a.push("--".into());
            a.push(r.path.clone());
            if r.start {
                run(
                    a,
                    with_start(base),
                    Some(format!("{host}: creating and starting a session…")),
                )
            } else {
                run(a, quick(base), None)
            }
        }
        Action::Fork(r) => {
            let mut a = json_args(&["session", "fork"]);
            if let Some(t) = &r.title {
                a.push(format!("--title={t}"));
            }
            match &r.group {
                None => {}
                // `--group=` (empty) is "ungrouped" there.
                Some(None) => a.push("--group=".into()),
                Some(Some(g)) if blank(g) => {
                    return Plan::Refused(format!("{host}: group name must not be empty"));
                }
                Some(Some(g)) => a.push(format!("--group={g}")),
            }
            if !r.start {
                a.push("--no-start".into());
            }
            a.push("--".into());
            a.push(r.source.clone());
            if r.start {
                run(
                    a,
                    with_start(base),
                    Some(format!("{host}: forking {}…", short_id(&r.source))),
                )
            } else {
                run(a, quick(base), None)
            }
        }
        Action::SetCollapsed { .. } => Plan::Refused(format!(
            "the fold state of {host}'s groups is kept on this machine; it is never sent to {host}"
        )),
        Action::DeleteGroup(name) => {
            run(json_args(&["group", "rm", "--", name]), quick(base), None)
        }
        Action::RenameGroup { from, to } => match from {
            // `group rename "" <to>` is "the ungrouped sessions" there.
            Some(f) if blank(f) => Plan::Refused(format!("{host}: no group named '{}'", f.trim())),
            _ => run(
                json_args(&["group", "rename", "--", from.as_deref().unwrap_or(""), to]),
                quick(base),
                None,
            ),
        },
        Action::Recover { group } => recover_plan(group.as_deref(), shown, host),
    }
}

/// Recover within the groups of `host` shown here (and within `group`
/// when one is given).
fn recover_plan(group: Option<&str>, shown: &GroupSelection, host: &str) -> Plan {
    let nothing = |why: String| Plan::Done(message(format!("nothing to recover on {host}: {why}")));
    match (group, shown) {
        (_, GroupSelection::Nothing) => nothing("none of its groups is shown here".into()),
        (Some(g), _) => {
            let g = g.trim();
            let as_group = if g.is_empty() { None } else { Some(g) };
            if shown.contains(as_group) {
                Plan::Recover(vec![g.to_string()])
            } else if g.is_empty() {
                nothing("its ungrouped sessions are not shown here".into())
            } else {
                nothing(format!(
                    "its group {} is not shown here",
                    clean(g, MAX_NAME_CHARS)
                ))
            }
        }
        (None, GroupSelection::All) => Plan::Recover(Vec::new()),
        (None, GroupSelection::Groups(l)) if l.is_empty() => {
            nothing("none of its groups is shown here".into())
        }
        (None, GroupSelection::Groups(l)) => {
            let mut v: Vec<String> = Vec::with_capacity(l.len());
            for g in l {
                let g = g.trim().to_string();
                if !v.contains(&g) {
                    v.push(g);
                }
            }
            Plan::Recover(v)
        }
    }
}

/// `recover --dry-run` within `groups` (it changes nothing).
pub fn recover_dry_run_args(groups: &[String]) -> Vec<String> {
    let mut a = json_args(&["recover", "--dry-run"]);
    a.extend(groups.iter().map(|g| format!("--group={g}")));
    a
}

/// `recover --yes` within `groups`, restarting at most `limit` sessions,
/// with `opts`' pause and verification window (spelled out, so the time
/// limit holds whatever that machine's defaults are).
pub fn recover_args(groups: &[String], limit: usize, opts: &RecoverOptions) -> Vec<String> {
    let mut a = json_args(&["recover", "--yes"]);
    a.push(format!("--limit={limit}"));
    a.push(format!("--spacing={}ms", opts.spacing.as_millis()));
    a.push(format!("--verify={}ms", opts.verify.as_millis()));
    a.extend(groups.iter().map(|g| format!("--group={g}")));
    a
}

/// Carry out `action` on `host` over its open connection and return what
/// the local path would. `shown` is the viewer's selection of that
/// machine's groups (recover restarts only within it); `progress` gets a
/// line for the status line before each long call.
pub fn perform(
    ssh: &Ssh,
    host: &Remote,
    shown: &GroupSelection,
    action: Action,
    progress: &mut dyn FnMut(String),
) -> Result<ActionOk, ActionFailed> {
    let base = ssh.command_timeout();
    match plan(&action, shown, &host.name, base) {
        Plan::Refused(e) => Err(ActionFailed::not_done(e)),
        Plan::Done(ok) => Ok(ok),
        Plan::Run(call) => {
            connected(ssh, host)?;
            if let Some(p) = &call.progress {
                progress(p.clone());
            }
            let out = send(ssh, host, command_name(&action), &call)?;
            read_answer(host, &action, &out)
        }
        Plan::Recover(groups) => {
            recover_on(ssh, host, &groups, &RecoverOptions::default(), progress)
        }
    }
}

/// Before a call that changes something there: the connection answers
/// (`-O check`), else "<name> is not connected" (the TUI's words; the
/// error's own text is the command line's, with its hint to connect at a
/// terminal), or the check's own error, without a call: nothing was sent.
/// A socket file alone is not enough: one left by a killed connection would
/// let the call through, the guard would stop it, and its
/// [`SshError::NotConnected`] (which can also come from a connection lost
/// during the call, so it says the command may have run) would claim a
/// call that never reached the other machine.
fn connected(ssh: &Ssh, host: &Remote) -> Result<(), ActionFailed> {
    match ssh.check(host) {
        Ok(Check::Open) => Ok(()),
        Ok(Check::Stale | Check::Closed) => Err(ActionFailed::not_done(format!(
            "{} is not connected",
            host.name
        ))),
        Err(e) => Err(ActionFailed::not_done(words(&host.name, &e))),
    }
}

/// `e` as the status line says it: its own text, but a machine that is
/// not connected in the TUI's words, "<name> is not connected", as the
/// preview and a failed attach say it. The error's own text is the command
/// line's, with its hint to connect "or this command at a terminal", which
/// has no place in the TUI.
fn words(host: &str, e: &SshError) -> String {
    match e {
        SshError::NotConnected(_) => format!("{host} is not connected"),
        e => e.to_string(),
    }
}

/// Run `call`, the command of `what`, on `host` (after [`connected`]):
/// its output, or the error of the call. A call whose ssh client never
/// started (the socket gone since [`connected`] looked, for example) sent
/// nothing: its error as [`words`] says it; one that started,
/// [`sent_error`].
pub fn send(ssh: &Ssh, host: &Remote, what: &str, call: &Call) -> Result<Output, ActionFailed> {
    ssh.try_run(host, &call.args, None, Some(call.timeout))
        .map_err(|e| {
            if e.started {
                sent_error(&host.name, what, &e.error)
            } else {
                ActionFailed::not_done(words(&host.name, &e.error))
            }
        })
}

/// Whether `e`, the error of a call handed to [`Ssh::run`] after
/// [`connected`] found the connection open, proves that the command
/// never ran on the other machine. (A call whose ssh client never started
/// sent nothing whatever its error; [`send`] tells that apart first.)
///
/// * Proves it: the ssh program is missing ([`SshError::NotFound`]) or
///   could not be started ([`SshError::Spawn`]: this relies on
///   `Ssh::exec` returning it only when the ssh program was never
///   started; a failure after the start is [`SshError::Failed`]), the
///   control path cannot be used ([`SshError::Runtime`]: the client never
///   reached the connection), the machine refused the session
///   ([`SshError::SessionRefused`]: the command was never started), no
///   agent-swarm there ([`SshError::RemoteMissing`]).
/// * Does not: the time limit ([`SshError::Timeout`]: the command there
///   goes on when this side's client is killed), the connection lost or
///   gone during the call ([`SshError::NotConnected`],
///   [`SshError::Failed`]), output over the limit
///   ([`SshError::Protocol`]: it ran), and the login errors
///   ([`SshError::AuthFailed`], [`SshError::HostKey`],
///   [`SshError::Unreachable`]), which a call over an open connection
///   gets only from a command there that exited 255 with such text;
///   a wait this side gave up while stopping ([`SshError::Cancelled`]:
///   the command there goes on); [`SshError::RemoteTooOld`],
///   [`SshError::OtherProto`], [`SshError::OtherLogin`] (an error of
///   connecting) and [`SshError::NotRunning`] (read from a session's
///   output) are not errors of a call, and claim nothing.
pub fn never_ran(e: &SshError) -> bool {
    match e {
        SshError::NotFound(_)
        | SshError::Spawn(_)
        | SshError::Runtime(_)
        | SshError::SessionRefused { .. }
        | SshError::RemoteMissing { .. } => true,
        SshError::NotConnected(_)
        | SshError::AuthFailed { .. }
        | SshError::HostKey { .. }
        | SshError::Unreachable { .. }
        | SshError::Timeout { .. }
        | SshError::RemoteTooOld { .. }
        | SshError::OtherProto { .. }
        | SshError::Protocol { .. }
        | SshError::Failed { .. }
        | SshError::Cancelled { .. }
        | SshError::OtherLogin { .. }
        | SshError::NotRunning { .. } => false,
    }
}

/// The error of a call of `what` that was sent to `host`: `e` as
/// [`words`] says it, and, unless `e` proves the command never ran, that
/// it may have been carried out there.
pub fn sent_error(host: &str, what: &str, e: &SshError) -> ActionFailed {
    if never_ran(e) {
        ActionFailed::not_done(words(host, e))
    } else {
        may_still(host, what, &words(host, e))
    }
}

/// `e`, and that `host` may still have carried out `what`.
fn may_still(host: &str, what: &str, e: &dyn std::fmt::Display) -> ActionFailed {
    ActionFailed::maybe_done(format!(
        "{e}; {host} may still have carried out `{what}`: look at its list before you repeat it"
    ))
}

/// Whether the exit status of a command that failed there proves it
/// refused, so nothing was done: 1 (its own reported error; some commands
/// have partial cases, see [`read_answer`]), 2 (the argument parser,
/// before anything is loaded), 126 and 127 (the shell could not run it).
/// agent-swarm never exits 255 itself: that, no status (this side's client
/// ended by a signal), 101 (a panic), 141 (a closed pipe), 128 and above
/// (a signal there) and any other may have cut it off after its work.
pub fn refused(out: &Output) -> bool {
    matches!(out.code, Some(1 | 2 | 126 | 127))
}

/// The error of `launch` or a started fork that exited 1 after it may have
/// created the session: its stdout starts an answer (which would say) that
/// cannot be read, or one that names no session.
fn maybe_created(host: &Remote, out: &Output) -> ActionFailed {
    ActionFailed::maybe_done(format!(
        "{}; {} may have created the session before the start failed: look at its list before \
         you repeat it",
        failure(host, out),
        host.name
    ))
}

/// A dry run to learn how many sessions there are to restart (and so the
/// time limit), then the run itself.
fn recover_on(
    ssh: &Ssh,
    host: &Remote,
    groups: &[String],
    opts: &RecoverOptions,
    progress: &mut dyn FnMut(String),
) -> Result<ActionOk, ActionFailed> {
    let base = ssh.command_timeout();
    let name = &host.name;
    connected(ssh, host)?;
    progress(format!(
        "recover on {name}: looking for sessions to restart…"
    ));
    // (a dry run changes nothing: its errors are what they are, in the
    // words of the status line; the connection can have gone since the
    // check above)
    let out = ssh
        .run(
            host,
            &recover_dry_run_args(groups),
            None,
            Some(with_pass(base)),
        )
        .map_err(|e| ActionFailed::not_done(words(name, &e)))?;
    let dry = read_recover(host, &out)?;
    if dry.items.is_empty() {
        return Ok(message(format!("nothing to recover on {name}")));
    }
    let waiting = waiting(&dry);
    let call = recover_run_call(groups, waiting, opts, base);
    let n = recover_count(waiting);
    progress(if n < waiting {
        format!(
            "recover on {name}: restarting {n} of {waiting} session(s), one every {} s…",
            opts.spacing.as_secs_f64()
        )
    } else {
        format!(
            "recover on {name}: restarting {n} session(s), one every {} s…",
            opts.spacing.as_secs_f64()
        )
    });
    let out = send(ssh, host, "recover", &call)?;
    recover_run_result(host, &out)
}

/// How many sessions a recover dry run found waiting to be restarted:
/// every item it neither skips nor leaves alone, an outcome this version
/// does not know (a newer agent-swarm there) included. It only bounds the
/// run's `--limit`; the other machine applies its own rules.
pub fn waiting(dry: &RecoverReport) -> usize {
    dry.items
        .iter()
        .filter(|i| !matches!(i.outcome, Outcome::Skipped | Outcome::NotAttempted))
        .count()
}

/// The result of a recover run there, from its output. A run that failed
/// without a report it may have restarted sessions before: exit 1 (a
/// session deleted meanwhile, a store error) says so; a status that is
/// not a refusal ([`refused`]) may have been cut off.
pub fn recover_run_result(host: &Remote, out: &Output) -> Result<ActionOk, ActionFailed> {
    let name = &host.name;
    let e = match read_recover_answer(host, out) {
        Ok(report) => return Ok(recover_ok(name, &report)),
        Err(Unread::Unreadable(detail)) if out.success() => {
            return Ok(carried_out(name, "recover", &detail));
        }
        Err(Unread::Failed(e)) => e,
        Err(Unread::Unreadable(detail)) => {
            ActionFailed::not_done(unreadable(name, "recover", &detail))
        }
    };
    Err(match out.code {
        Some(1) => ActionFailed::maybe_done(format!(
            "{e}; {name} may have restarted sessions before it failed: look at its list before \
             you recover again"
        )),
        _ if refused(out) => e,
        _ => may_still(name, "recover", &e),
    })
}

/// How many of `waiting` sessions one recover there restarts.
pub fn recover_count(waiting: usize) -> usize {
    waiting.min(MAX_REMOTE_RECOVER)
}

/// The run of a recover there that `waiting` sessions wait for (from its
/// dry run's answer): at most [`MAX_REMOTE_RECOVER`] of them, and a time
/// limit for that many.
pub fn recover_run_call(
    groups: &[String],
    waiting: usize,
    opts: &RecoverOptions,
    base: Duration,
) -> Call {
    let n = recover_count(waiting);
    Call {
        args: recover_args(groups, n, opts),
        timeout: recover_limit(base, n, opts),
        progress: None,
    }
}

/// The result of a recover report, as the local path words it (with the
/// machine's name). Sessions it did not attempt are ones that went down
/// after the dry run or are over [`MAX_REMOTE_RECOVER`]: the user set no
/// `--limit`, so they are worded as what is left to do.
pub fn recover_ok(host: &str, report: &RecoverReport) -> ActionOk {
    let bad = report.count(Outcome::Failed) + report.count(Outcome::Died);
    ActionOk {
        message: Some(if report.items.is_empty() {
            format!("nothing to recover on {host}")
        } else {
            format!(
                "recover on {host}: {}",
                recover::report_line_with(report, &|n| format!(
                    "{n} more to restart: recover again"
                ))
            )
        }),
        warning: bad > 0,
        ..ActionOk::default()
    }
}

/// Why an answer gave no result.
enum Unread {
    /// The command failed there: this is its error.
    Failed(ActionFailed),
    /// What it printed is not the answer (this says why).
    Unreadable(String),
}

/// `recover --json`'s report: printed also when it exits 1 (something
/// failed or died).
pub fn read_recover(host: &Remote, out: &Output) -> Result<RecoverReport, ActionFailed> {
    read_recover_answer(host, out).map_err(|e| match e {
        Unread::Failed(e) => e,
        Unread::Unreadable(detail) => {
            ActionFailed::not_done(unreadable(&host.name, "recover", &detail))
        }
    })
}

fn read_recover_answer(host: &Remote, out: &Output) -> Result<RecoverReport, Unread> {
    if !out.success() && out.code != Some(1) {
        return Err(Unread::Failed(ActionFailed::not_done(failure(host, out))));
    }
    match find_json(&out.stdout, MAX_RECOVER_ANSWER_BYTES) {
        Ok(v) => serde_json::from_value(v).map_err(|e| Unread::Unreadable(e.to_string())),
        Err(_) if !out.success() => Err(Unread::Failed(ActionFailed::not_done(failure(host, out)))),
        Err(detail) => Err(Unread::Unreadable(detail)),
    }
}

/// The JSON value at the end of `stdout` (an action's answer, at most
/// [`MAX_ANSWER_BYTES`]); see [`find_json`].
pub fn json_answer(stdout: &str) -> Option<Value> {
    find_json(stdout, MAX_ANSWER_BYTES).ok()
}

/// The JSON value at the end of `stdout`, or why there is none. The
/// answer is pretty-printed (its nested lines are indented), so its value
/// starts at the last line that starts with `{` or `[`; a login shell's
/// greeting before it is skipped, also one with such lines. Tried from
/// the end, at most [`MAX_ANSWER_STARTS`] of them (each parse reads to the
/// end), and only when `stdout` is at most `max` bytes.
fn find_json(stdout: &str, max: usize) -> Result<Value, String> {
    if stdout.len() > max {
        return Err(format!(
            "an answer of {} bytes, larger than this command's can be ({} KiB)",
            stdout.len(),
            max >> 10
        ));
    }
    for start in answer_starts(stdout) {
        if let Ok(v) = serde_json::from_str::<Value>(&stdout[start..]) {
            return Ok(v);
        }
    }
    Err(no_json(stdout))
}

/// Where lines that start with `{` or `[` begin in `s`: the last
/// [`MAX_ANSWER_STARTS`] of them, last first.
pub fn answer_starts(s: &str) -> Vec<usize> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(MAX_ANSWER_STARTS);
    let mut end = b.len();
    while out.len() < MAX_ANSWER_STARTS {
        // the start of the line that ends before `end`
        let start = b[..end]
            .iter()
            .rposition(|&c| c == b'\n')
            .map_or(0, |i| i + 1);
        if matches!(b.get(start), Some(b'{' | b'[')) && start < end {
            out.push(start);
        }
        if start == 0 {
            break;
        }
        end = start - 1;
    }
    out
}

/// `s` safe for the status line: every control character written out
/// (`\n`, `\u{1b}`), at most `max` characters (then `…`).
pub fn clean(s: &str, max: usize) -> String {
    let mut out = String::with_capacity(s.len().min(max) + 3);
    let mut n = 0;
    for c in s.chars() {
        let mut push = |c: char| {
            if n >= max {
                return false;
            }
            out.push(c);
            n += 1;
            true
        };
        let fits = if c.is_control() {
            c.escape_default().all(&mut push)
        } else {
            push(c)
        };
        if !fits {
            out.push('…');
            break;
        }
    }
    out
}

/// What the other machine's agent-swarm said when it failed: its error
/// line (`agent-swarm: …`, and the lines after it, as for an ambiguous
/// name), else clap's `error: …` line, else its last line.
pub fn remote_message(stderr: &str) -> Option<String> {
    let lines: Vec<&str> = stderr.lines().map(|l| l.trim_end_matches('\r')).collect();
    const OURS: &str = "agent-swarm: ";
    let text = if let Some(i) = lines
        .iter()
        .rposition(|l| l.starts_with(OURS) && !l.starts_with("agent-swarm: warning:"))
    {
        std::iter::once(&lines[i][OURS.len()..])
            .chain(lines[i + 1..].iter().copied())
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    } else if let Some(l) = lines.iter().find_map(|l| l.strip_prefix("error: ")) {
        l.trim().to_string()
    } else {
        lines
            .iter()
            .rev()
            .map(|l| l.trim())
            .find(|l| !l.is_empty())?
            .to_string()
    };
    (!text.is_empty()).then(|| clean(&text, MAX_MESSAGE_CHARS))
}

/// The error of a command that failed there.
pub fn failure(host: &Remote, out: &Output) -> String {
    if out.code == Some(127) {
        return SshError::RemoteMissing {
            host: host.name.clone(),
            bin: host.bin.clone(),
        }
        .to_string();
    }
    let status = match out.code {
        Some(c) => format!("exit {c}"),
        None => "no exit status".to_string(),
    };
    match remote_message(&out.stderr) {
        Some(m) => format!("{}: {m}", host.name),
        None => format!(
            "{}: agent-swarm failed ({status}) and said nothing",
            host.name
        ),
    }
}

fn unreadable(host: &str, what: &str, detail: &str) -> String {
    format!(
        "unreadable answer from {host} to `{what}`: {}",
        clean(detail, MAX_MESSAGE_CHARS)
    )
}

/// The result of a command that exited 0 there but whose answer cannot be
/// read: it was carried out, so a warning (with nothing to select or
/// attach to), never an error that reads as "nothing happened".
fn carried_out(host: &str, what: &str, detail: &str) -> ActionOk {
    ActionOk {
        message: Some(format!(
            "{host} carried out `{what}`, but its answer could not be read: {}",
            clean(detail, MAX_MESSAGE_CHARS)
        )),
        warning: true,
        select: None,
        attach: None,
    }
}

fn no_json(stdout: &str) -> String {
    let got = stdout.trim();
    if got.is_empty() {
        return "no output".to_string();
    }
    let head: String = got.chars().take(QUOTE_CHARS).collect();
    let more = if got.chars().count() > QUOTE_CHARS {
        "…"
    } else {
        ""
    };
    format!("no JSON in {head:?}{more}")
}

/// A string field of an answer.
fn text<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

/// The name of the command `action` runs (for an unreadable answer).
fn command_name(action: &Action) -> &'static str {
    match action {
        Action::Start(_) | Action::StartThenAttach(_) => "session start",
        Action::Stop(_) => "session stop",
        Action::Restart(_) => "session restart",
        Action::Delete(_) => "rm",
        Action::Ack(_) => "session ack",
        Action::Rename { .. } => "rename",
        Action::Move { .. } => "group move",
        Action::Add(r) if r.start => "launch",
        Action::Add(_) => "add",
        Action::Fork(_) => "session fork",
        Action::SetCollapsed { .. } => "-",
        Action::DeleteGroup(_) => "group rm",
        Action::RenameGroup { .. } => "group rename",
        Action::Recover { .. } => "recover",
    }
}

/// Whether the command of `action` prints its JSON also when it exits 1:
/// a partial success (created or forked, but the start failed).
fn answers_on_failure(action: &Action) -> bool {
    matches!(action, Action::Add(AddRequest { start: true, .. }))
        || matches!(action, Action::Fork(ForkRequest { start: true, .. }))
        || matches!(action, Action::Recover { .. })
}

/// Turn the answer of `action`'s command on `host` into the local path's
/// result. Exit 0 with an answer that cannot be read: carried out, a
/// warning ([`carried_out`]); a non-zero exit stays an error, which says
/// the command may have been carried out unless its status is a refusal
/// ([`refused`]).
pub fn read_answer(host: &Remote, action: &Action, out: &Output) -> Result<ActionOk, ActionFailed> {
    let what = command_name(action);
    if matches!(action, Action::SetCollapsed { .. }) {
        return Err(ActionFailed::not_done(unreadable(
            &host.name,
            what,
            "not an action for another machine",
        )));
    }
    match read_answer_as(host, action, out) {
        Ok(ok) => Ok(ok),
        // A failure that already says "may" (`maybe_created`) gets no second
        // "may". This cannot be reached today: `maybe_created` comes only
        // with exit 1, which `refused` keeps out of this arm. The guard is
        // here so that a later change to `refused`, or to which statuses
        // answer, cannot put two "may" sentences in one error.
        Err(Unread::Failed(e)) if !e.maybe_done && !out.success() && !refused(out) => {
            Err(may_still(&host.name, what, &e))
        }
        Err(Unread::Failed(e)) => Err(e),
        Err(Unread::Unreadable(detail)) if out.success() => {
            Ok(carried_out(&host.name, what, &detail))
        }
        Err(Unread::Unreadable(detail)) => Err(ActionFailed::not_done(unreadable(
            &host.name, what, &detail,
        ))),
    }
}

fn read_answer_as(host: &Remote, action: &Action, out: &Output) -> Result<ActionOk, Unread> {
    let answers = out.success() || (out.code == Some(1) && answers_on_failure(action));
    if !answers {
        return Err(Unread::Failed(ActionFailed::not_done(failure(host, out))));
    }
    // `launch` and a started fork print what they made before the start
    // fails, and nothing on stdout when they refuse: with the start of an
    // answer there that cannot be read, a session may be there. Text with
    // no such line is a greeting of the shell there, not an answer. (A
    // greeting line that itself starts with `{` or `[` counts as the start
    // of one: "may" is the safe side.)
    let launched = matches!(
        action,
        Action::Add(AddRequest { start: true, .. }) | Action::Fork(ForkRequest { start: true, .. })
    );
    let v = match find_json(&out.stdout, MAX_ANSWER_BYTES) {
        Ok(v) => v,
        Err(_) if !out.success() && launched && !answer_starts(&out.stdout).is_empty() => {
            return Err(Unread::Failed(maybe_created(host, out)));
        }
        Err(_) if !out.success() => {
            return Err(Unread::Failed(ActionFailed::not_done(failure(host, out))));
        }
        Err(detail) => return Err(Unread::Unreadable(detail)),
    };
    let bad = |detail: &str| Unread::Unreadable(detail.to_string());
    // An answer of `launch` or a started fork after exit 1 that names no
    // session: the start failed, and the session may have been created.
    let made = |e: Unread| {
        if out.success() {
            e
        } else {
            Unread::Failed(maybe_created(host, out))
        }
    };
    // A session object: its id (required) and title (its id when missing).
    let session = |v: &Value| -> Result<(String, String), Unread> {
        let id = text(v, "id").ok_or_else(|| bad("no session id in the answer"))?;
        let title = text(v, "title").unwrap_or(id);
        Ok((id.to_string(), clean(title, MAX_NAME_CHARS)))
    };
    Ok(match action {
        Action::Start(_) => message(format!("started {}", session(&v)?.1)),
        Action::Stop(_) => message(format!("stopped {}", session(&v)?.1)),
        Action::Restart(_) => message(format!("restarted {}", session(&v)?.1)),
        Action::StartThenAttach(_) => ActionOk {
            attach: Some(session(&v)?.0),
            ..ActionOk::default()
        },
        Action::Delete(id) => {
            let removed = text(&v, "removed").ok_or_else(|| bad("no `removed` in the answer"))?;
            let title = text(&v, "title").unwrap_or(if removed.is_empty() { id } else { removed });
            message(format!("deleted {}", clean(title, MAX_NAME_CHARS)))
        }
        Action::Ack(id) => {
            let changed = v
                .get("acknowledged")
                .and_then(Value::as_bool)
                .ok_or_else(|| bad("no `acknowledged` in the answer"))?;
            let title = clean(text(&v, "title").unwrap_or(id), MAX_NAME_CHARS);
            message(if changed {
                format!("acknowledged {title}")
            } else {
                format!("{title} had nothing to acknowledge")
            })
        }
        Action::Rename { .. } => message(format!("renamed to {}", session(&v)?.1)),
        Action::Move { .. } => {
            let (_, title) = session(&v)?;
            match v.get("group") {
                Some(Value::String(g)) => {
                    message(format!("moved {title} to {}", clean(g, MAX_NAME_CHARS)))
                }
                Some(Value::Null) => message(format!("{title} is now ungrouped")),
                _ => return Err(bad("no `group` in the answer")),
            }
        }
        Action::Add(r) if r.start => {
            let (id, title) = v
                .get("session")
                .ok_or_else(|| bad("no `session` in the answer"))
                .and_then(session)
                .map_err(made)?;
            match start_error(&v) {
                Some(e) => ActionOk {
                    message: Some(format!("created {title}, but starting it failed: {e}")),
                    warning: true,
                    select: Some(id),
                    attach: None,
                },
                None if out.success() => ActionOk {
                    message: Some(format!("created and started {title}")),
                    select: Some(id),
                    ..ActionOk::default()
                },
                None => return Err(Unread::Failed(ActionFailed::not_done(failure(host, out)))),
            }
        }
        Action::Add(_) => {
            let (id, title) = session(&v)?;
            ActionOk {
                message: Some(format!("created {title}")),
                select: Some(id),
                ..ActionOk::default()
            }
        }
        Action::Fork(r) => {
            let (id, title) = session(&v).map_err(made)?;
            let source = v
                .get("source")
                .and_then(|s| text(s, "title"))
                .unwrap_or(&r.source);
            let forked = format!("forked {} as {title}", clean(source, MAX_NAME_CHARS));
            let (msg, warning) = match (r.start, start_error(&v)) {
                (false, _) => (forked, false),
                (true, Some(e)) => (format!("{forked}, but starting it failed: {e}"), true),
                (true, None) if out.success() => (format!("{forked} and started it"), false),
                (true, None) => {
                    return Err(Unread::Failed(ActionFailed::not_done(failure(host, out))));
                }
            };
            ActionOk {
                message: Some(msg),
                warning,
                select: Some(id),
                attach: None,
            }
        }
        Action::DeleteGroup(name) => {
            text(&v, "removed").ok_or_else(|| bad("no `removed` in the answer"))?;
            message(format!("deleted group {}", clean(name, MAX_NAME_CHARS)))
        }
        Action::RenameGroup { from, .. } => {
            let to = clean(
                text(&v, "group").ok_or_else(|| bad("no `group` in the answer"))?,
                MAX_NAME_CHARS,
            );
            message(match from {
                Some(from) => format!("renamed group {} to {to}", clean(from, MAX_NAME_CHARS)),
                None => format!("moved the ungrouped sessions to group {to}"),
            })
        }
        Action::Recover { .. } => {
            let report: RecoverReport =
                serde_json::from_value(v).map_err(|e| bad(&e.to_string()))?;
            recover_ok(&host.name, &report)
        }
        // (refused by `read_answer` before)
        Action::SetCollapsed { .. } => return Err(bad("not an action for another machine")),
    })
}

/// `start_error` of a `launch` or `session fork` answer, made safe.
fn start_error(v: &Value) -> Option<String> {
    text(v, "start_error").map(|e| clean(e, MAX_MESSAGE_CHARS))
}

#[cfg(test)]
mod tests;
