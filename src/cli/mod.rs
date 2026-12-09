//! Command line front end.

pub mod args;
pub mod doctor;
pub mod host;
pub mod output;
pub mod remote;

use std::io::{IsTerminal, Read, Write};
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use clap::{CommandFactory, Parser};
use serde_json::json;

use crate::core::agent_deck::{self, ImportOptions};
use crate::core::config::{Config, TEMPLATE};
use crate::core::model::{Session, Status};
use crate::core::paths::Paths;
use crate::core::util::{now_ms, short_id, write_atomic};
use crate::core::{Context, ForkOptions, ListFilter, NewSession, gc};

use args::{
    AddArgs, ApiCmd, Cli, Cmd, ConfigCmd, GroupCmd, ImportCmd, InboxCmd, NotifyCmd, SessionCmd,
};

/// Rust ignores SIGPIPE, so writing to a closed pipe (`agent-swarm list |
/// head`) makes `print!` panic. End like any other command-line tool
/// instead: killed by SIGPIPE, silently.
fn die_quietly_on_broken_pipe() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let msg = info
            .payload()
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| info.payload().downcast_ref::<&str>().copied())
            .unwrap_or("");
        if msg.contains("Broken pipe") {
            let _ = signal_hook::low_level::emulate_default_handler(signal_hook::consts::SIGPIPE);
            std::process::exit(141);
        }
        previous(info);
    }));
}

/// Process entry point used by `src/main.rs`.
pub fn main() -> ExitCode {
    die_quietly_on_broken_pipe();
    let raw: Vec<std::ffi::OsString> = std::env::args_os().collect();
    let is_hook = raw.get(1).is_some_and(|a| a == "hook");
    // `-H <name>` before the subcommand: run it on another machine. Without
    // it (and always for `hook`) the parser below decides as before.
    if let Some(fwd) = remote::pre_parse(&raw) {
        return remote::main(fwd);
    }
    let cli = match Cli::try_parse_from(&raw) {
        Ok(c) => c,
        Err(e) => {
            if is_hook {
                // Hooks must never fail Claude, even when invoked oddly.
                return ExitCode::SUCCESS;
            }
            e.exit();
        }
    };
    if let Some(Cmd::Hook {
        event,
        session,
        hook_gen,
        data_dir,
    }) = &cli.command
    {
        init_logging_minimal();
        crate::core::hook::run(&crate::core::hook::HookArgs {
            event: event.clone(),
            session: session.clone(),
            hook_gen: *hook_gen,
            data_dir: data_dir.clone(),
        });
        log::logger().flush();
        return ExitCode::SUCCESS;
    }
    match run(cli) {
        Ok(code) => code,
        Err(e) => {
            log::error!("{e:#}");
            log::logger().flush();
            eprintln!("agent-swarm: {e:#}");
            ExitCode::FAILURE
        }
    }
}

/// Logging for hooks: no config parsing (speed); env level or info.
fn init_logging_minimal() {
    if let Ok(paths) = Paths::from_env() {
        let level = std::env::var(crate::core::log::ENV_LOG)
            .ok()
            .and_then(|l| crate::core::log::parse_level(&l))
            .unwrap_or(log::LevelFilter::Info);
        crate::core::log::init(paths.log_file(), level, 10, 1);
    }
}

fn init_logging(paths: &Paths, config: &Config) {
    crate::core::log::init(
        paths.log_file(),
        config.effective_log_level(),
        config.log.max_size_mb,
        config.log.max_files,
    );
}

fn load_ctx() -> Result<Context> {
    let paths = Paths::from_env()?;
    let config = Config::load(&paths.config_file())?;
    init_logging(&paths, &config);
    Ok(Context::from_parts(paths, config)?)
}

fn print_json(v: &impl serde::Serialize) -> Result<()> {
    let mut out = std::io::stdout().lock();
    let r = serde_json::to_writer_pretty(&mut out, v)
        .map_err(std::io::Error::from)
        .and_then(|()| writeln!(out));
    match r {
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {
            // like print!: the reader is gone (see die_quietly_on_broken_pipe)
            let _ = signal_hook::low_level::emulate_default_handler(signal_hook::consts::SIGPIPE);
            std::process::exit(141);
        }
        r => Ok(r?),
    }
}

fn run(cli: Cli) -> Result<ExitCode> {
    let json = cli.json;
    if let Some(h) = &cli.host {
        // (`-H` before the subcommand is handled by `remote::pre_parse`.)
        bail!("-H/--host must come before the subcommand: `agent-swarm -H {h} <command> ...`");
    }
    let Some(cmd) = cli.command else {
        let ctx = load_ctx()?;
        startup_gc(&ctx);
        // Group names are stored trimmed.
        let group = cli
            .group
            .map(|g| crate::core::manager::normalize_group(&g).to_string());
        let opts = crate::tui::TuiOptions { group };
        return crate::tui::run(ctx, opts).map(|signal| match signal {
            // Like a shell: 128 + the signal that ended the TUI.
            Some(sig) => ExitCode::from(u8::try_from(128 + sig).unwrap_or(1)),
            None => ExitCode::SUCCESS,
        });
    };
    if cli.group.is_some() {
        bail!(
            "-g/--group before a subcommand only applies to the TUI; \
             put it after the subcommand (e.g. `agent-swarm list -g <group>`)"
        );
    }
    match cmd {
        Cmd::Version => {
            if json {
                print_json(
                    &json!({ "name": "agent-swarm", "version": env!("CARGO_PKG_VERSION") }),
                )?;
            } else {
                println!("agent-swarm {}", env!("CARGO_PKG_VERSION"));
            }
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Completion { shell } => {
            let mut c = Cli::command();
            clap_complete::generate(shell, &mut c, "agent-swarm", &mut std::io::stdout());
            Ok(ExitCode::SUCCESS)
        }
        Cmd::Config(c) => cmd_config(c, json),
        Cmd::Notify(c) => cmd_notify(c, json),
        Cmd::Doctor { reset_perf } => doctor::run(json, reset_perf),
        Cmd::Import(ic) => cmd_import(ic, json),
        Cmd::Api(a) => cmd_api(a),
        Cmd::Host(h) => host::run(h, json),
        Cmd::Hook { .. } => Ok(ExitCode::SUCCESS),
        other => {
            let ctx = load_ctx()?;
            let r = dispatch(&ctx, other, json);
            ctx.flush_perf();
            r
        }
    }
}

fn startup_gc(ctx: &Context) {
    if let Err(e) = gc::cheap(ctx) {
        log::warn!("startup gc failed: {e}");
    }
}

fn new_session_req(a: &AddArgs) -> NewSession {
    NewSession {
        path: a.path.clone(),
        title: a.title.clone(),
        group: a.group.clone(),
        tool: a.tool.clone(),
        account: a.account.clone(),
        parent: a.parent.clone(),
        no_parent: a.no_parent,
    }
}

fn read_message(message: Option<String>, file: Option<&Path>) -> Result<Option<String>> {
    match (message, file) {
        (Some(m), _) => Ok(Some(m)),
        (None, Some(f)) if f == Path::new("-") => {
            let mut s = String::new();
            std::io::stdin()
                .read_to_string(&mut s)
                .context("reading message from stdin")?;
            Ok(Some(s))
        }
        (None, Some(f)) => Ok(Some(
            std::fs::read_to_string(f).with_context(|| format!("reading {}", f.display()))?,
        )),
        (None, None) => Ok(None),
    }
}

/// Target or the current session.
fn target_or_current(ctx: &Context, target: Option<&str>) -> Result<Session> {
    match target {
        Some(t) => Ok(ctx.resolve(t)?),
        None => ctx.current_session()?.ok_or_else(|| {
            anyhow!("not inside an agent-swarm session; pass a session id or title")
        }),
    }
}

fn print_session(s: &Session, json: bool, verb: &str) -> Result<()> {
    if json {
        print_json(s)
    } else {
        println!("{verb} {} ({})", s.title, short_id(&s.id));
        Ok(())
    }
}

fn dispatch(ctx: &Context, cmd: Cmd, json: bool) -> Result<ExitCode> {
    match cmd {
        Cmd::Add(a) => {
            let s = ctx.add_session(new_session_req(&a))?;
            print_session(&s, json, "added")?;
        }
        Cmd::Launch(l) => {
            let msg = read_message(l.message.clone(), l.message_file.as_deref())?;
            let out = ctx.launch_session(
                new_session_req(&l.add),
                msg.as_deref(),
                Duration::from_secs(l.wait_secs),
            )?;
            if json {
                // (also when the start failed: the session was created)
                print_json(&json!({
                    "session": out.session,
                    "message_sent": out.message_sent,
                    "note": out.note,
                    "start_error": out.start_error,
                }))?;
            } else if out.start_error.is_none() {
                println!(
                    "launched {} ({})",
                    out.session.title,
                    short_id(&out.session.id)
                );
                if out.message_sent {
                    println!("message sent");
                }
            }
            if let Some(e) = &out.start_error {
                log::error!("launch: {e}");
                eprintln!("agent-swarm: {e}");
                return Ok(ExitCode::FAILURE);
            }
            if let Some(n) = &out.note {
                eprintln!("agent-swarm: {n}");
                return Ok(ExitCode::FAILURE);
            }
        }
        Cmd::List(mut l) => {
            startup_gc(ctx);
            // Group names are stored trimmed.
            l.group = l
                .group
                .map(|g| crate::core::manager::normalize_group(&g).to_string());
            let sessions: Vec<Session> = if l.no_refresh {
                ctx.list_sessions(&ListFilter {
                    include_archived: l.all || l.archived,
                    group: l.group.clone(),
                    status: None,
                })?
            } else {
                let report = ctx.status_pass()?;
                if let Some(e) = &report.tmux_error {
                    eprintln!("agent-swarm: warning: tmux unavailable, statuses may be stale: {e}");
                }
                report
                    .sessions
                    .into_iter()
                    .filter(|s| l.all || l.archived || s.archived_at.is_none())
                    .filter(|s| l.group.as_ref().is_none_or(|g| s.group.as_ref() == Some(g)))
                    .collect()
            };
            let sessions: Vec<Session> = sessions
                .into_iter()
                .filter(|s| !l.archived || s.archived_at.is_some())
                .collect();
            let deaths = ctx.db.last_deaths()?;
            if json {
                let mut out = Vec::with_capacity(sessions.len());
                for s in &sessions {
                    let mut v = serde_json::to_value(s)?;
                    if let Some(o) = v.as_object_mut() {
                        o.insert("reason".into(), json!(output::reason(s, deaths.get(&s.id))));
                        o.insert(
                            "last_death".into(),
                            json!(deaths.get(&s.id).map(|d| &d.summary)),
                        );
                    }
                    out.push(v);
                }
                print_json(&out)?;
            } else if sessions.is_empty() {
                if l.archived {
                    println!("no archived sessions");
                } else {
                    println!("no sessions (add one with `agent-swarm add <path>`)");
                }
            } else {
                print!("{}", output::sessions_table(&sessions, &deaths, now_ms()));
            }
        }
        Cmd::Status(a) => {
            startup_gc(ctx);
            let sessions = if a.no_refresh {
                ctx.list_sessions(&ListFilter::default())?
            } else {
                let r = ctx.status_pass()?;
                if let Some(e) = &r.tmux_error {
                    eprintln!("agent-swarm: warning: tmux unavailable, statuses may be stale: {e}");
                }
                r.sessions
                    .into_iter()
                    .filter(|s| s.archived_at.is_none())
                    .collect()
            };
            let count = |st: Status| sessions.iter().filter(|s| s.status == st).count();
            if json {
                let mut m = serde_json::Map::new();
                m.insert("total".into(), json!(sessions.len()));
                for st in Status::ALL {
                    m.insert(st.as_str().into(), json!(count(st)));
                }
                print_json(&m)?;
            } else {
                let parts: Vec<String> = Status::ALL
                    .iter()
                    .map(|st| format!("{} {}", count(*st), st.as_str()))
                    .collect();
                println!("{} sessions: {}", sessions.len(), parts.join(", "));
            }
        }
        Cmd::Rm { target, force } => {
            let s = ctx.resolve(&target)?;
            ctx.remove_session(&s.id, force)?;
            if json {
                print_json(&json!({ "removed": s.id, "title": s.title }))?;
            } else {
                println!("removed {} ({})", s.title, short_id(&s.id));
            }
        }
        Cmd::Rename { target, title } => {
            let s = ctx.resolve(&target)?;
            let s = ctx.rename_session(&s.id, &title)?;
            print_session(&s, json, "renamed to")?;
        }
        Cmd::Session(sc) => return cmd_session(ctx, sc, json),
        Cmd::Group(g) => cmd_group(ctx, g, json)?,
        Cmd::Inbox(i) => cmd_inbox(ctx, i, json)?,
        Cmd::Recover(r) => return cmd_recover(ctx, &r, json),
        Cmd::Gc { dry_run } => {
            let r = gc::run(
                ctx,
                gc::GcOptions {
                    dry_run,
                    tmux: true,
                },
            )?;
            if json {
                print_json(&r)?;
            } else {
                let verb = if dry_run { "would remove" } else { "removed" };
                println!(
                    "{verb}: {} runtime dirs, {} orphan tmux sessions, {} paste buffers, {} old events",
                    r.runtime_dirs.len(),
                    r.tmux_sessions.len(),
                    r.tmux_buffers.len(),
                    r.events_pruned
                );
                for d in &r.runtime_dirs {
                    println!("  dir     {d}");
                }
                for t in &r.tmux_sessions {
                    println!("  tmux    {t}");
                }
                for e in &r.errors {
                    eprintln!("  error   {e}");
                }
            }
        }
        Cmd::Version
        | Cmd::Completion { .. }
        | Cmd::Config(_)
        | Cmd::Notify(_)
        | Cmd::Doctor { .. }
        | Cmd::Import(_)
        | Cmd::Api(_)
        | Cmd::Host(_)
        | Cmd::Hook { .. } => {
            bail!("internal error: command dispatched twice")
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_session(ctx: &Context, sc: SessionCmd, json: bool) -> Result<ExitCode> {
    match sc {
        SessionCmd::Start { target } => {
            let s = ctx.resolve(&target)?;
            let s = ctx.start_session(&s.id)?;
            print_session(&s, json, "started")?;
        }
        SessionCmd::Stop { target } => {
            let s = ctx.resolve(&target)?;
            let s = ctx.stop_session(&s.id)?;
            print_session(&s, json, "stopped")?;
        }
        SessionCmd::Restart { target } => {
            let s = ctx.resolve(&target)?;
            let s = ctx.restart_session(&s.id)?;
            print_session(&s, json, "restarted")?;
        }
        SessionCmd::Fork {
            target,
            title,
            group,
            no_start,
        } => {
            let src = ctx.resolve(&target)?;
            let s = ctx.fork_session(
                &src.id,
                ForkOptions {
                    title,
                    // An empty (or blank) group ungroups.
                    group: group.map(|g| Some(g).filter(|g| !g.trim().is_empty())),
                },
            )?;
            let forked = format!(
                "forked {} as {} ({})",
                output::clean(&src.qualified_title()),
                output::clean(&s.qualified_title()),
                short_id(&s.id)
            );
            let (s, start_error) = if no_start {
                (s, None)
            } else {
                match ctx.start_session(&s.id) {
                    Ok(started) => (started, None),
                    // The fork exists: with --json it is printed too.
                    Err(e) if json => (ctx.get_session(&s.id).unwrap_or(s), Some(e.to_string())),
                    Err(e) => bail!("{forked}, but starting it failed: {e}"),
                }
            };
            if json {
                let mut v = serde_json::to_value(&s)?;
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("source".into(), json!({ "id": src.id, "title": src.title }));
                    obj.insert("start_error".into(), json!(start_error));
                }
                print_json(&v)?;
                if let Some(e) = start_error {
                    bail!("{forked}, but starting it failed: {e}");
                }
            } else if no_start {
                println!("{forked}");
            } else {
                println!("{forked} and started it");
            }
        }
        SessionCmd::Attach { target, no_start } => {
            if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
                bail!("attach needs an interactive terminal");
            }
            let s = ctx.resolve(&target)?;
            if !ctx.is_running(&s)? {
                if no_start {
                    bail!("session '{}' is not running", s.title);
                }
                ctx.start_session(&s.id)?;
            }
            ctx.attach(&s.id)?;
        }
        SessionCmd::Send {
            target,
            message,
            message_file,
            no_enter,
            raw,
        } => {
            let s = ctx.resolve(&target)?;
            let Some(msg) = read_message(message, message_file.as_deref())? else {
                bail!("nothing to send: give a message or --message-file");
            };
            let from = if raw {
                ctx.send_text(&s.id, &msg, !no_enter)?;
                None
            } else {
                ctx.send_message(&s.id, &msg, !no_enter)?
            };
            if json {
                print_json(&json!({ "sent": true, "session": s.id, "from": from }))?;
            }
        }
        SessionCmd::Output {
            target,
            lines,
            escapes,
        } => {
            let s = ctx.resolve(&target)?;
            let text = ctx.capture_output(&s.id, lines, escapes)?;
            if !json && !ctx.is_running(&s)? {
                eprintln!(
                    "agent-swarm: {} is not running; these are the last lines recorded when it ended",
                    s.title
                );
            }
            if json {
                print_json(&json!({
                    "id": s.id,
                    "title": s.title,
                    "lines": text.lines().collect::<Vec<_>>(),
                }))?;
            } else {
                println!("{text}");
            }
        }
        SessionCmd::Show { target } => {
            let s = ctx.resolve(&target)?;
            let imported = ctx.db.imported_from(&s.id)?;
            let deaths = ctx.deaths(&s.id, 5)?;
            // On demand only (never in a status pass): ask the user journal
            // whether an OOM killer ended the last launch.
            let oom = deaths.first().and_then(oom_lookup);
            // Whether it runs: by its pane, as start/attach/recover decide
            // (an error status can have a live process); unknown, not "no",
            // when tmux cannot be asked.
            let pane = output::PaneState::from_result(ctx.is_running(&s));
            if json {
                let mut v = serde_json::to_value(&s)?;
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("imported_from".into(), json!(imported));
                    obj.insert("deaths".into(), json!(deaths));
                    obj.insert("oom".into(), json!(oom));
                    obj.insert("pane_live".into(), json!(pane.live()));
                    obj.insert("tmux_error".into(), json!(pane.error()));
                }
                print_json(&v)?;
            } else {
                print!("{}", output::session_details(&s, &pane, &deaths, now_ms()));
                if let Some(a) = s.archived_at {
                    println!(
                        "{:<14} {} ago",
                        "archived",
                        crate::core::util::format_age(a, now_ms())
                    );
                }
                if let Some(src) = imported {
                    println!("{:<14} {}", "imported from", output::clean(&src));
                }
                print!("{}", output::deaths_section(&deaths, now_ms(), true));
                if let Some(o) = oom {
                    println!("  journal: {o}");
                }
            }
        }
        SessionCmd::Current => match ctx.current_session()? {
            Some(s) => {
                if json {
                    print_json(&s)?;
                } else {
                    println!("{} {}", s.id, s.title);
                }
            }
            None => {
                if json {
                    print_json(&serde_json::Value::Null)?;
                } else {
                    eprintln!("agent-swarm: not inside an agent-swarm session");
                }
                return Ok(ExitCode::FAILURE);
            }
        },
        SessionCmd::Children { target } => {
            let p = target_or_current(ctx, target.as_deref())?;
            let kids = ctx.children(&p.id)?;
            if json {
                print_json(&kids)?;
            } else if kids.is_empty() {
                println!("{} has no children", p.title);
            } else {
                let deaths = ctx.db.last_deaths()?;
                print!("{}", output::sessions_table(&kids, &deaths, now_ms()));
            }
        }
        SessionCmd::Archive { target, stop } => {
            let s = ctx.resolve(&target)?;
            let s = ctx.archive_session(&s.id, stop)?;
            print_session(&s, json, "archived")?;
        }
        SessionCmd::Unarchive { target } => {
            let s = ctx.resolve(&target)?;
            let s = ctx.unarchive_session(&s.id)?;
            print_session(&s, json, "unarchived")?;
        }
        SessionCmd::Ack { target } => {
            let s = ctx.resolve(&target)?;
            let changed = ctx.acknowledge(&s.id)?;
            if json {
                print_json(&json!({ "acknowledged": changed, "session": s.id, "title": s.title }))?;
            } else if changed {
                println!("acknowledged {}", s.title);
            } else {
                println!("{} had nothing to acknowledge", s.title);
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// For a launch killed by SIGKILL, or one whose tmux server vanished: what
/// the user journal says about its unit (systemd-oomd, kernel OOM killer).
fn oom_lookup(d: &crate::core::death::DeathRecord) -> Option<String> {
    use crate::core::death::Cause;
    let unit = match d.cause {
        Cause::Signal if d.exit_signal == Some(9) => d.unit.as_deref(),
        Cause::ServerGone | Cause::SessionGone => d.server_unit.as_deref(),
        _ => None,
    }?;
    crate::core::systemd::journal_oom_lookup(unit, d.at())
}

fn cmd_recover(ctx: &Context, a: &args::RecoverArgs, json: bool) -> Result<ExitCode> {
    use crate::core::recover::{self, Outcome, RecoverOptions};
    let opts = RecoverOptions {
        dry_run: a.dry_run,
        group: None,
        groups: a
            .group
            .iter()
            .map(|g| crate::core::manager::normalize_group(g).to_string())
            .collect(),
        limit: a.limit,
        spacing: a.spacing,
        verify: a.verify,
    };
    if !a.dry_run && !a.yes {
        // Show the plan first, then ask (never restart without consent).
        let cands = recover::candidates_in(ctx, &opts.chosen_groups(), true)?;
        let n = cands.iter().filter(|c| c.skip.is_none()).count();
        let n = a.limit.map_or(n, |l| n.min(l));
        if n == 0 {
            if json {
                print_json(&recover::RecoverReport::default())?;
            } else {
                println!("nothing to recover");
                for c in cands.iter().filter(|c| c.skip.is_some()) {
                    println!(
                        "  left stopped  {}: {}",
                        c.session.title,
                        c.skip.as_deref().unwrap_or("")
                    );
                }
            }
            return Ok(ExitCode::SUCCESS);
        }
        if !std::io::stdin().is_terminal() {
            bail!(
                "recover would restart {n} session(s); pass --yes to do it (or --dry-run to see them)"
            );
        }
        println!("These sessions were meant to be running:");
        for c in &cands {
            let why = c
                .last_death
                .as_ref()
                .map(|d| d.summary.clone())
                .unwrap_or_else(|| "-".into());
            let mark = if c.skip.is_some() { "skip" } else { "    " };
            println!(
                "  {mark} {}  {why}",
                crate::core::text::fit(&c.session.title, 30)
            );
        }
        print!(
            "Restart {n} session(s), one every {}? [y/N] ",
            crate::core::util::format_duration_ms(
                i64::try_from(a.spacing.as_millis()).unwrap_or(i64::MAX)
            )
        );
        std::io::stdout().flush()?;
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if !matches!(answer.trim(), "y" | "Y" | "yes") {
            println!("nothing restarted");
            return Ok(ExitCode::SUCCESS);
        }
    }
    let mut progress = |it: &recover::RecoverItem| {
        if !json {
            let tag = match it.outcome {
                Outcome::WouldRestart => "would restart",
                Outcome::Up => "up",
                Outcome::StartedUnconfirmed => "started?",
                Outcome::Died => "died",
                Outcome::Failed => "failed",
                Outcome::Skipped => "left stopped",
                Outcome::NotAttempted => "not attempted",
                // (only read back from another machine; never produced here)
                Outcome::Unknown => "unknown",
            };
            let detail = match (it.outcome, &it.previous_end) {
                (Outcome::WouldRestart, Some(p)) => format!("{} (ended: {p})", it.detail),
                _ => it.detail.clone(),
            };
            println!(
                "{tag:<14} {}  {detail}",
                crate::core::text::fit(&it.title, 30)
            );
        }
    };
    let report = recover::recover(ctx, &opts, &mut progress)?;
    if json {
        print_json(&report)?;
    } else if report.items.is_empty() {
        println!("nothing to recover");
    } else {
        println!("{}", recover::report_line(&report));
    }
    let bad = report.count(Outcome::Failed) + report.count(Outcome::Died);
    Ok(if bad > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

fn cmd_group(ctx: &Context, g: GroupCmd, json: bool) -> Result<()> {
    match g {
        GroupCmd::List => {
            let groups = ctx.list_groups()?;
            if json {
                print_json(&groups)?;
            } else if groups.is_empty() {
                println!("no groups");
            } else {
                let rows: Vec<Vec<(String, String)>> = groups
                    .iter()
                    .map(|g| {
                        vec![
                            (g.name.clone(), g.name.clone()),
                            (g.session_count.to_string(), g.session_count.to_string()),
                        ]
                    })
                    .collect();
                print!("{}", output::table(&["GROUP", "SESSIONS"], &rows));
            }
        }
        GroupCmd::Add { name } => {
            ctx.add_group(&name)?;
            let name = crate::core::manager::normalize_group(&name);
            if json {
                print_json(&json!({ "group": name }))?;
            } else {
                println!("group {name} ready");
            }
        }
        GroupCmd::Rm { name } => {
            ctx.remove_group(&name)?;
            let name = crate::core::manager::normalize_group(&name);
            if json {
                print_json(&json!({ "removed": name }))?;
            } else {
                println!("removed group {name}");
            }
        }
        GroupCmd::Rename { name, new_name } => {
            // An empty (or blank) name stands for the ungrouped sessions.
            let from = Some(crate::core::manager::normalize_group(&name)).filter(|f| !f.is_empty());
            let to = ctx.rename_group(from, &new_name)?;
            if json {
                print_json(&json!({ "group": to, "from": from }))?;
            } else if let Some(from) = from {
                println!("renamed group {from} to {to}");
            } else {
                println!("moved the ungrouped sessions to group {to}");
            }
        }
        GroupCmd::Move { target, group } => {
            let s = ctx.resolve(&target)?;
            // An empty (or blank) group ungroups.
            let group = group.filter(|g| !g.trim().is_empty());
            let s = ctx.move_session(&s.id, group.as_deref())?;
            if json {
                print_json(&s)?;
            } else {
                match &s.group {
                    Some(g) => println!("moved {} to {g}", s.title),
                    None => println!("{} is now ungrouped", s.title),
                }
            }
        }
    }
    Ok(())
}

fn cmd_inbox(ctx: &Context, i: InboxCmd, json: bool) -> Result<()> {
    let (target, drain) = match i {
        InboxCmd::Drain { target } => (target, true),
        InboxCmd::Peek { target } => (target, false),
    };
    let s = target_or_current(ctx, target.as_deref())?;
    let items = if drain {
        ctx.drain_inbox(&s.id)?
    } else {
        ctx.peek_inbox(&s.id)?
    };
    if json {
        print_json(&items)?;
    } else {
        for it in &items {
            println!("[{}] {}", it.kind, it.body);
        }
    }
    Ok(())
}

fn cmd_import(ic: ImportCmd, json: bool) -> Result<ExitCode> {
    let ImportCmd::AgentDeck(a) = ic;
    let paths = Paths::from_env()?;
    let config = Config::load(&paths.config_file())?;
    init_logging(&paths, &config);
    let env = |k: &str| std::env::var(k).ok();
    let from = match a.from {
        Some(f) => f,
        None => agent_deck::default_data_dir(env)
            .ok_or_else(|| anyhow!("cannot locate agent-deck's data directory; pass --from"))?,
    };
    let db_path = agent_deck::resolve_db_path(&from, &a.profile);
    let deck_config = a
        .deck_config
        .or_else(|| agent_deck::default_config_file(env));
    if a.accounts_only {
        let Some(file) = deck_config.filter(|p| p.is_file()) else {
            bail!("agent-deck's config.toml not found; pass --deck-config <file>");
        };
        let text = std::fs::read_to_string(&file)
            .with_context(|| format!("reading {}", file.display()))?;
        let profiles =
            agent_deck::parse_profiles(&text).map_err(|m| anyhow!("{}: {m}", file.display()))?;
        let toml = agent_deck::accounts_toml(&profiles, &config);
        if json {
            print_json(&json!({ "accounts_toml": toml }))?;
        } else {
            match toml {
                Some(t) => print!("# Add to {}:\n{t}", paths.config_file().display()),
                None => println!("# every agent-deck account profile is already configured"),
            }
        }
        return Ok(ExitCode::SUCCESS);
    }
    if !db_path.is_file() {
        bail!(
            "agent-deck database not found at {} (use --from <agent-deck data dir or state.db> / --profile)",
            db_path.display()
        );
    }
    // A dry run only reads agent-swarm's store (and creates nothing).
    let ctx = if a.dry_run {
        Context::open_read_only(paths, config)?
    } else {
        Context::from_parts(paths, config)?
    };
    let report = agent_deck::import(
        &ctx,
        &ImportOptions {
            db_path,
            config_path: deck_config,
            dry_run: a.dry_run,
            include_archived: a.include_archived,
            busy_timeout: Duration::from_millis(a.busy_timeout_ms),
        },
    )?;
    if !a.dry_run {
        ctx.flush_perf();
    }
    if json {
        print_json(&report)?;
    } else {
        print!(
            "{}",
            output::import_report(&report, &ctx.paths.config_file())
        );
    }
    Ok(ExitCode::SUCCESS)
}

/// `api snapshot`: always exactly one marker line on stdout, also when the
/// config or the database cannot be used (the error is in the snapshot);
/// exit 1 when the snapshot carries an error.
fn cmd_api(c: ApiCmd) -> Result<ExitCode> {
    use crate::core::api::{self, GroupSelection, Snapshot};
    let (groups, all_groups) = match c {
        ApiCmd::Snapshot { groups, all_groups } => (groups, all_groups),
        ApiCmd::Serve { own } => return cmd_api_serve(own),
        ApiCmd::Standby => return cmd_api_standby(),
    };
    let sel = GroupSelection::from_flags(&groups, all_groups);
    let snap = match load_ctx() {
        Ok(ctx) => {
            let s = api::build(&ctx, &sel);
            ctx.flush_perf();
            s
        }
        Err(e) => Snapshot::failed(format!("{e:#}")),
    };
    println!("{}", snap.to_line());
    Ok(if snap.error.is_some() {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

/// `api serve`: the channel of `core::serve` on stdin and stdout. Each
/// call runs `own` (the path the other machine starts this agent-swarm
/// by), or this binary's own path; `api snapshot`, the call made every
/// poll, is answered in this process ([`SnapshotsInside`]).
fn cmd_api_serve(own: Option<std::path::PathBuf>) -> Result<ExitCode> {
    let exe = own.unwrap_or_else(crate::core::current_exe);
    // This program's own file is watched too: where `exe` is a wrapper
    // that starts it, a new agent-swarm behind the unchanged wrapper must
    // end this process's answers (it answers snapshots with its own code
    // and its own open store).
    let this: Vec<std::path::PathBuf> = std::env::current_exe().ok().into_iter().collect();
    let inside = std::sync::Arc::new(SnapshotsInside::default());
    let answering = std::sync::Arc::clone(&inside);
    crate::core::serve::serve(
        std::io::stdin().lock(),
        std::io::stdout(),
        &exe,
        &this,
        move |req| answering.answer(req),
    );
    inside.flush();
    Ok(ExitCode::SUCCESS)
}

/// `api standby`: everything an attach needs is loaded, then one line is
/// read from the terminal, the session to attach to, and it is attached as
/// `session attach --no-start` does. Nothing typed is shown while it
/// waits. Input that ends first is a quiet exit (the TUI there quit).
fn cmd_api_standby() -> Result<ExitCode> {
    use crate::core::serve::file_id;
    use rustix::termios::{
        InputModes, LocalModes, OptionalActions, OutputModes, tcgetattr, tcsetattr,
    };
    let stdin = std::io::stdin();
    if !stdin.is_terminal() || !std::io::stdout().is_terminal() {
        bail!("api standby needs a terminal");
    }
    let this = std::env::current_exe().ok();
    let this_id = this.as_deref().and_then(file_id);
    let ids = |paths: &Paths| {
        (
            file_id(&paths.config_file()),
            file_id(&paths.db_file()).map(|id| (id.0, id.1)),
        )
    };
    // (a context that cannot be made now is made, and reported, at the
    // attach)
    let mut kept = load_ctx().ok().map(|ctx| (ids(&ctx.paths), ctx));
    // The terminal as an attach finds it (the pty of a standby starts raw:
    // lines, signals and newlines as at any terminal), without echo while
    // waiting. A line at a time: what is typed after the session's id is
    // tmux's, not ours.
    let found = tcgetattr(&stdin).context("reading the terminal's settings")?;
    let mut sane = found.clone();
    sane.input_modes.insert(InputModes::ICRNL);
    sane.output_modes
        .insert(OutputModes::OPOST | OutputModes::ONLCR);
    sane.local_modes
        .insert(LocalModes::ICANON | LocalModes::ISIG | LocalModes::ECHO);
    let mut quiet = sane.clone();
    quiet.local_modes.remove(LocalModes::ECHO);
    tcsetattr(&stdin, OptionalActions::Now, &quiet).context("setting up the terminal")?;
    println!("{}", remote::STANDBY_MARKER);
    let idle = rustix::event::Timespec {
        tv_sec: i64::try_from(remote::STANDBY_IDLE.as_secs()).unwrap_or(600),
        tv_nsec: 0,
    };
    let deadline = std::time::Instant::now() + remote::STANDBY_IDLE;
    let waited = loop {
        let mut fds = [rustix::event::PollFd::new(
            &stdin,
            rustix::event::PollFlags::IN,
        )];
        match rustix::event::poll(&mut fds, Some(&idle)) {
            Err(rustix::io::Errno::INTR) if std::time::Instant::now() < deadline => {}
            Ok(n) => break n > 0,
            Err(_) => break false,
        }
    };
    let mut line = String::new();
    let read = if waited {
        // (unbuffered: nothing past the line's end is taken)
        let mut byte = [0u8; 1];
        loop {
            match rustix::io::read(&stdin, &mut byte) {
                Ok(1) if byte[0] == b'\n' => break true,
                Ok(1) => line.push(char::from(byte[0])),
                Err(rustix::io::Errno::INTR) => {}
                _ => break false,
            }
            if line.len() > 256 {
                break false;
            }
        }
    } else {
        false
    };
    let _ = tcsetattr(&stdin, OptionalActions::Now, &sane);
    if !waited {
        return Ok(ExitCode::from(remote::STANDBY_REPLACED));
    }
    let id = line.trim();
    if !read || id.is_empty() {
        return Ok(ExitCode::SUCCESS);
    }
    if this_id.is_some() && this.as_deref().and_then(file_id) != this_id {
        // Another agent-swarm is here by now (it may have changed the
        // store): that one attaches.
        return Ok(ExitCode::from(remote::STANDBY_REPLACED));
    }
    let paths = Paths::from_env()?;
    let ctx = match kept.take() {
        Some((was, ctx)) if was == ids(&paths) => ctx,
        _ => load_ctx()?,
    };
    let s = ctx.resolve(id)?;
    if !ctx.is_running(&s)? {
        bail!("session '{}' is not running", s.title);
    }
    ctx.attach(&s.id)?;
    ctx.flush_perf();
    Ok(ExitCode::SUCCESS)
}

/// How often `api serve` writes its timings to the store.
const SERVE_PERF_FLUSH: std::time::Duration = std::time::Duration::from_secs(60);

/// `api snapshot` answered inside `api serve`: the same status pass and
/// the same line as the command prints, without a process start, a config
/// read and a database open for every poll. The context (config, open
/// database) is kept between polls and made anew when the config file
/// changes or another file is at the store's path. Whatever cannot be
/// answered here (a context that cannot be made, arguments that are not a
/// plain `api snapshot`, a snapshot asked for while another one is being
/// made here) is left to the command, which says what is wrong in its own
/// words: nothing here ever waits for another request.
#[derive(Default)]
struct SnapshotsInside {
    state: std::sync::Mutex<Option<KeptContext>>,
}

struct KeptContext {
    ctx: Context,
    /// The config file the context was made from.
    config: Option<crate::core::serve::FileId>,
    /// The store's file (device and inode: its size and times change with
    /// every write).
    store: Option<(u64, u64)>,
    flushed: std::time::Instant,
}

impl SnapshotsInside {
    fn answer(&self, req: &crate::core::serve::Request) -> Option<crate::core::serve::Answer> {
        use crate::core::api::{self, GroupSelection};
        if req.stdin.is_some() {
            return None;
        }
        let words = std::iter::once("agent-swarm").chain(req.args.iter().map(String::as_str));
        let cli = Cli::try_parse_from(words).ok()?;
        let (groups, all_groups) = match cli {
            Cli {
                json: false,
                group: None,
                host: None,
                command: Some(Cmd::Api(ApiCmd::Snapshot { groups, all_groups })),
            } => (groups, all_groups),
            _ => return None,
        };
        let sel = GroupSelection::from_flags(&groups, all_groups);
        // (busy with another snapshot: this one is the command's, as
        // every one was before, so a slow pass holds up no other)
        let mut state = match self.state.try_lock() {
            Ok(s) => s,
            Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return None,
        };
        let paths = Paths::from_env().ok()?;
        let config = crate::core::serve::file_id(&paths.config_file());
        let store_of =
            |paths: &Paths| crate::core::serve::file_id(&paths.db_file()).map(|id| (id.0, id.1));
        let store = store_of(&paths);
        if state
            .as_ref()
            .is_none_or(|k| k.config != config || k.store != store)
        {
            // (the old one's timings first; a failure leaves none kept,
            // and the command reports it)
            if let Some(old) = state.take() {
                old.ctx.flush_perf();
            }
            let ctx = load_ctx().ok()?;
            *state = Some(KeptContext {
                // (looked at again: opening may have made the file)
                store: store_of(&ctx.paths),
                ctx,
                config,
                flushed: std::time::Instant::now(),
            });
        }
        let kept = state.as_mut()?;
        let snap = api::build(&kept.ctx, &sel);
        if snap.error.is_some() {
            // The pass failed (the store, perhaps): a new context next
            // time, as every single command has one.
            let line = snap.to_line();
            *state = None;
            return Some(crate::core::serve::Answer {
                code: Some(1),
                stdout: format!("{line}\n"),
                ..Default::default()
            });
        }
        if kept.flushed.elapsed() >= SERVE_PERF_FLUSH {
            kept.ctx.flush_perf();
            kept.flushed = std::time::Instant::now();
        }
        Some(crate::core::serve::Answer {
            code: Some(0),
            stdout: format!("{}\n", snap.to_line()),
            ..Default::default()
        })
    }

    /// Write the timings gathered since the last write (at the end).
    fn flush(&self) {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(k) = state.as_ref() {
            k.ctx.flush_perf();
        }
    }
}

fn cmd_config(c: ConfigCmd, json: bool) -> Result<ExitCode> {
    let paths = Paths::from_env()?;
    let file = paths.config_file();
    match c {
        ConfigCmd::Path => {
            if json {
                print_json(&json!({ "path": file, "exists": file.exists() }))?;
            } else {
                println!("{}", file.display());
            }
        }
        ConfigCmd::Show => {
            let cfg = Config::load(&file)?;
            if json {
                print_json(&cfg)?;
            } else {
                print!(
                    "{}",
                    toml::to_string_pretty(&cfg).context("serializing config")?
                );
            }
        }
        ConfigCmd::Init { force } => {
            if file.exists() && !force {
                bail!(
                    "{} already exists (use --force to overwrite)",
                    file.display()
                );
            }
            write_atomic(&file, TEMPLATE.as_bytes())
                .with_context(|| format!("writing {}", file.display()))?;
            if json {
                print_json(&json!({ "path": file }))?;
            } else {
                println!("wrote {}", file.display());
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn cmd_notify(c: NotifyCmd, json: bool) -> Result<ExitCode> {
    use crate::core::notify::{self, Delivery};
    let paths = Paths::from_env()?;
    let config = Config::load(&paths.config_file())?;
    init_logging(&paths, &config);
    let cfg = &config.notify;
    match c {
        NotifyCmd::Sounds => {
            let sounds = notify::list_sounds(&paths);
            if json {
                print_json(&sounds)?;
            } else {
                let w = sounds.iter().map(|s| s.name.len()).max().unwrap_or(0);
                for s in &sounds {
                    let mut used = Vec::new();
                    if cfg.sound_for(notify::NotifyEvent::Done) == Some(s.name.as_str()) {
                        used.push("done");
                    }
                    if cfg.sound_for(notify::NotifyEvent::Input) == Some(s.name.as_str()) {
                        used.push("input");
                    }
                    let used = if used.is_empty() {
                        String::new()
                    } else {
                        format!("  ({})", used.join(", "))
                    };
                    let from = if s.builtin {
                        "built in".to_string()
                    } else {
                        s.path.display().to_string()
                    };
                    println!("{:<w$}  {from}{used}", s.name);
                }
                // (on stderr: stdout is one sound per line)
                eprintln!(
                    "(your own: .oga, .ogg, .wav, .flac, .opus or .mp3 files in {})",
                    notify::own_sounds_dir(&paths.config_dir).display()
                );
            }
        }
        NotifyCmd::Play { sound } => {
            let spec = match sound
                .or_else(|| cfg.sound_for(notify::NotifyEvent::Done).map(str::to_string))
            {
                Some(s) => s,
                None => bail!("no sound given and [notify] sound is not set"),
            };
            let child = notify::start_sound(cfg, &paths, &spec).map_err(|e| anyhow!("{e}"))?;
            let problems = notify::wait(
                vec![(notify::SOUND_PLAYER.into(), child)],
                notify::DELIVER_TIMEOUT,
            );
            if let Some(p) = problems.first() {
                bail!("{p}");
            }
        }
        NotifyCmd::Test { event } => {
            if !cfg.desktop && cfg.sound_for(event).is_none() {
                bail!(
                    "[notify] makes no sound and shows no popup for {event}: set `desktop = true` \
                     or a sound (`agent-swarm notify sounds` lists them; `N` in the TUI)"
                );
            }
            let d = Delivery {
                event,
                session_id: "test".into(),
                name: "agent-swarm".into(),
                text: format!("a test {event} notification"),
            };
            let s = notify::start(cfg, &paths, &d);
            let mut problems = s.problems;
            problems.extend(notify::wait(s.children, notify::DELIVER_TIMEOUT));
            if json {
                print_json(&json!({ "event": event, "problems": problems }))?;
            }
            if !problems.is_empty() {
                if !json {
                    for p in &problems {
                        eprintln!("agent-swarm: {p}");
                    }
                }
                return Ok(ExitCode::FAILURE);
            }
        }
        NotifyCmd::Deliver {
            event,
            session,
            name,
            tmux,
            text,
        } => {
            let d = Delivery {
                event,
                session_id: session,
                name,
                text,
            };
            let t = crate::core::tmux::Tmux::new(
                &config.tmux.binary,
                &config.effective_socket_name(),
                Duration::from_millis(config.tmux.command_timeout_ms),
            );
            let attached = || tmux.as_deref().is_some_and(|n| notify::attached(&t, n));
            for p in notify::deliver(cfg, &paths, attached, &d) {
                log::warn!("notify {} for {}: {p}", d.event, d.name);
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}
