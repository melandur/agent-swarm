//! `agent-swarm doctor`.

use std::collections::HashSet;
use std::process::ExitCode;

use anyhow::Result;
use serde::Serialize;

use crate::core::config::Config;
use crate::core::model::Tool;
use crate::core::paths::Paths;
use crate::core::{Context, gc, util};

mod hosts;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Ok,
    Info,
    Warn,
    Fail,
}

#[derive(Debug, Clone, Serialize)]
pub struct Check {
    pub name: &'static str,
    pub level: Level,
    pub message: String,
}

#[derive(Debug, Clone, Serialize)]
struct Metric {
    name: String,
    count: i64,
    mean_us: f64,
    ewma_us: f64,
    max_us: i64,
    last_us: i64,
}

pub fn run(json: bool, reset_perf: bool) -> Result<ExitCode> {
    let mut checks: Vec<Check> = Vec::new();
    let mut add = |name: &'static str, level: Level, message: String| {
        checks.push(Check {
            name,
            level,
            message,
        })
    };

    add(
        "version",
        Level::Info,
        format!(
            "agent-swarm {} ({})",
            env!("CARGO_PKG_VERSION"),
            crate::core::current_exe().display()
        ),
    );
    let paths = Paths::from_env()?;
    let cfg_file = paths.config_file();
    let config = match Config::load(&cfg_file) {
        Ok(c) => {
            let note = if cfg_file.exists() {
                ""
            } else {
                " (not present; using defaults)"
            };
            add("config", Level::Ok, format!("{}{note}", cfg_file.display()));
            c
        }
        Err(e) => {
            add("config", Level::Fail, e.to_string());
            Config::default()
        }
    };
    // [keys] problems never stop the TUI (it reports them too): warnings.
    // (as the TUI: the actions for other machines take their default keys
    // only with [hosts])
    let keymap = crate::tui::keys::Keymap::with_machines(&config.keys, !config.hosts.is_empty());
    if keymap.problems().is_empty() {
        let custom = crate::tui::keys::Cmd::all()
            .filter(|c| keymap.is_custom(*c))
            .count();
        let what = match custom {
            0 => "TUI keys: the defaults".to_string(),
            n => format!("TUI keys: {n} changed from the defaults"),
        };
        add("keys", Level::Ok, what);
    } else {
        for p in keymap.problems() {
            add("keys", Level::Warn, format!("[keys] {p}"));
        }
    }
    // The TUI's colours here (NO_COLOR, COLORTERM); a name that is no theme
    // never stops the TUI (the default applies): a warning.
    let theme = crate::tui::theme::choose_from_env(&config.tui.theme);
    if let Some(p) = &theme.problem {
        add("theme", Level::Warn, p.clone());
    }
    let level = if theme.fallback.is_some() {
        Level::Info
    } else {
        Level::Ok
    };
    add("theme", level, theme.summary());
    notify_checks(&config, &paths, &mut add);
    crate::core::log::init(
        paths.log_file(),
        config.effective_log_level(),
        config.log.max_size_mb,
        config.log.max_files,
    );
    add(
        "log",
        Level::Info,
        format!(
            "{} (level {}, max {} MB x {})",
            paths.log_file().display(),
            config.effective_log_level(),
            config.log.max_size_mb,
            u64::from(config.log.max_files) + 1
        ),
    );
    // Other machines: only with [hosts] (the output stays as it was
    // without them).
    hosts::checks(&config, &paths, &mut add);

    // Read-only from here on: doctor never creates the store, never runs
    // migrations and never writes status changes (only --reset-perf writes).
    let db_exists = paths.db_file().exists();
    let ctx = match Context::open_read_only(paths.clone(), config.clone()) {
        Ok(c) => c,
        Err(e) => {
            add("database", Level::Fail, e.to_string());
            return finish(json, &checks, &[]);
        }
    };

    match ctx.tmux.version() {
        Ok(v) => add("tmux", Level::Ok, format!("{v} ('{}')", config.tmux.binary)),
        Err(e) => add("tmux", Level::Fail, e.to_string()),
    }
    match ctx.tmux.list_session_names() {
        Ok(names) => {
            let running = ctx.tmux.server_running().unwrap_or(false);
            add(
                "tmux server",
                Level::Ok,
                format!(
                    "socket '{}' ({}): {}",
                    ctx.tmux.socket_name(),
                    ctx.tmux.socket_path().display(),
                    if running {
                        format!("running, {} sessions", names.len())
                    } else {
                        "not running (starts with the first session)".into()
                    }
                ),
            );
        }
        Err(e) => add("tmux server", Level::Fail, e.to_string()),
    }

    let claude_cmd = config.tool_config(&Tool::Claude).command;
    let claude_cmd = util::expand_tilde(&claude_cmd, util::home_dir().as_deref());
    match util::which(&claude_cmd.to_string_lossy()) {
        Some(p) => add("claude", Level::Ok, format!("{}", p.display())),
        None => add(
            "claude",
            Level::Warn,
            format!(
                "'{}' not found in PATH; claude sessions cannot start",
                claude_cmd.display()
            ),
        ),
    }

    let schema = ctx.db.schema_version().unwrap_or(-1);
    if !db_exists {
        add(
            "database",
            Level::Info,
            format!(
                "{} does not exist yet (created by the first command)",
                paths.db_file().display()
            ),
        );
    } else if std::fs::metadata(paths.db_file()).is_ok_and(|m| m.len() == 0) {
        add(
            "database",
            Level::Info,
            format!(
                "{} is empty (initialised by the next command)",
                paths.db_file().display()
            ),
        );
    } else {
        let migrate = if schema < crate::core::db::SCHEMA_VERSION {
            format!(
                "; will be migrated to v{} by the next command",
                crate::core::db::SCHEMA_VERSION
            )
        } else {
            String::new()
        };
        match ctx.db.quick_check() {
            Ok(r) if r == "ok" => add(
                "database",
                Level::Ok,
                format!(
                    "{} (schema v{schema}{migrate}, integrity ok)",
                    ctx.db.path().display()
                ),
            ),
            Ok(r) => add("database", Level::Fail, format!("integrity check: {r}")),
            Err(e) => add("database", Level::Fail, e.to_string()),
        }
    }

    let ids: HashSet<String> = ctx
        .db
        .session_ids()
        .unwrap_or_default()
        .into_iter()
        .collect();
    let dirs = gc::orphan_runtime_dirs(&ctx, &ids);
    let tmux_orphans = gc::orphan_tmux_sessions(&ctx).unwrap_or_default();
    let level = if dirs.is_empty() && tmux_orphans.is_empty() {
        Level::Ok
    } else {
        Level::Warn
    };
    add(
        "orphans",
        level,
        format!(
            "{} runtime dirs, {} tmux sessions without a session row{}",
            dirs.len(),
            tmux_orphans.len(),
            if level == Level::Warn {
                " (run `agent-swarm gc`)"
            } else {
                ""
            }
        ),
    );

    server_checks(&ctx, &config, &mut add);

    match ctx.status_pass_dry() {
        Ok(r) => {
            let n = r.sessions.len();
            let archived = r
                .sessions
                .iter()
                .filter(|s| s.archived_at.is_some())
                .count();
            match &r.tmux_error {
                Some(e) => add("status pass", Level::Fail, format!("tmux failed: {e}")),
                None => add(
                    "status pass",
                    Level::Ok,
                    format!(
                        "dry run (nothing written): {n} sessions ({archived} archived, skipped), \
                         1 tmux call, {} pending changes, {:.1} ms",
                        r.changes.len(),
                        r.elapsed.as_secs_f64() * 1000.0
                    ),
                ),
            }
            // Only from a view recover itself would trust: with a tmux error
            // (panes alive under a server this process cannot reach) a
            // session missing from the snapshot is not known to be down.
            if let (Some(snap), None) = (&r.snapshot, &r.tmux_error) {
                let down = crate::core::recover::wanted_but_down(&r.sessions, snap, None);
                if !down.is_empty() {
                    add(
                        "recover",
                        Level::Warn,
                        format!(
                            "{} session(s) were meant to be running but are not ({}); \
                             `agent-swarm recover --dry-run` shows them",
                            down.len(),
                            down.iter()
                                .take(5)
                                .map(|s| s.title.as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        ),
                    );
                }
            }
        }
        Err(e) => add("status pass", Level::Fail, e.to_string()),
    }
    death_checks(&ctx, &mut add);
    add(
        "inbox",
        Level::Info,
        format!(
            "wake_parents = {}",
            if config.inbox.wake_parents {
                "true (idle parents are woken by status passes)"
            } else {
                "false"
            }
        ),
    );

    if let Ok(n) = crate::core::agent_deck::imported_count(ctx.db.conn()) {
        if n > 0 {
            add(
                "import",
                Level::Info,
                format!("{n} sessions imported from agent-deck"),
            );
        }
    }

    // This process's own timings are not persisted (that would be a write).
    let metrics: Vec<Metric> = ctx
        .db
        .list_metrics()
        .unwrap_or_default()
        .into_iter()
        .map(|m| Metric {
            mean_us: if m.count > 0 {
                m.total_us as f64 / m.count as f64
            } else {
                0.0
            },
            name: m.name,
            count: m.count,
            ewma_us: m.ewma_us,
            max_us: m.max_us,
            last_us: m.last_us,
        })
        .collect();
    if reset_perf && db_exists {
        // The one write doctor does, and only when asked.
        crate::core::Db::open(&paths.db_file())?.reset_metrics()?;
    }
    finish(json, &checks, &metrics)
}

/// Where the tmux server lives (cgroup, OOM preference), how a new one
/// would be started, and whether panes got scopes of their own.
fn server_checks(
    ctx: &Context,
    config: &Config,
    add: &mut impl FnMut(&'static str, Level, String),
) {
    use crate::core::systemd;
    let plan = ctx.server_launch_plan();
    let how = match (&plan.error, plan.mode, &plan.unit, &plan.note) {
        (Some(e), _, _, _) => (Level::Fail, e.clone()),
        (None, crate::core::config::LaunchAs::Scope, Some(u), _) => (
            Level::Ok,
            format!(
                "launch_as = \"{}\": a new server starts in its own scope {u} \
                 (ManagedOOMPreference=avoid)",
                config.tmux.launch_as.as_str()
            ),
        ),
        (None, _, _, Some(n)) => (Level::Info, n.clone()),
        _ => (Level::Info, "the server starts directly".into()),
    };
    add("server launch", how.0, how.1);
    let info = match ctx.tmux.server_info() {
        Ok(Some(i)) => i,
        Ok(None) => return,
        Err(e) => {
            add("server cgroup", Level::Warn, e.to_string());
            return;
        }
    };
    let (pid, _start) = info;
    let Some(cg) = systemd::cgroup_of(pid) else {
        add(
            "server cgroup",
            Level::Info,
            format!("server pid {pid}: cgroup not readable"),
        );
        return;
    };
    let unit = systemd::unit_of_cgroup(&cg);
    let pref = systemd::is_unit_name(&unit)
        .then(|| systemd::unit_property(&unit, "ManagedOOMPreference"))
        .flatten()
        .unwrap_or_else(|| "?".into());
    let xattr = systemd::oomd_xattr(&cg)
        .map(|x| format!(", cgroup xattrs: {x}"))
        .unwrap_or_default();
    let own = unit.starts_with("agent-swarm-tmux-");
    let (level, hint) = if own {
        (Level::Ok, String::new())
    } else if unit.starts_with("tmux-spawn-") {
        (
            Level::Warn,
            " (inside a tmux pane's scope: if that pane's scope is stopped or OOM-killed, every \
             session dies; stop all sessions so the next start uses its own scope)"
                .to_string(),
        )
    } else {
        (
            Level::Info,
            " (not its own scope: the server shares the fate of this unit)".to_string(),
        )
    };
    add(
        "server cgroup",
        level,
        format!("pid {pid} in {unit} (ManagedOOMPreference={pref}{xattr}){hint}"),
    );
    // Panes that never got a scope of their own share the server's fate.
    if let Ok(snap) = ctx.tmux.list_panes() {
        let live: Vec<u32> = snap
            .sessions
            .values()
            .filter(|p| !p.dead)
            .filter_map(|p| p.pid)
            .collect();
        let shared = live
            .iter()
            .filter(|p| systemd::cgroup_of(**p).as_deref() == Some(cg.as_str()))
            .count();
        let level = if shared == 0 { Level::Ok } else { Level::Warn };
        add(
            "pane scopes",
            level,
            format!(
                "{} live panes, {shared} sharing the server's cgroup; protect_panes = {}",
                live.len(),
                config.tmux.protect_panes
            ),
        );
    }
}

/// Deaths in the last 24 h and 7 days, grouped by cause.
fn death_checks(ctx: &Context, add: &mut impl FnMut(&'static str, Level, String)) {
    if !ctx.db.has_deaths() {
        add(
            "deaths",
            Level::Info,
            "no death records yet (the database is migrated to schema v3 by the next command)"
                .into(),
        );
        return;
    }
    let now = crate::core::util::now_ms();
    for (name, window, label) in [
        ("deaths 24h", 86_400_000i64, "last 24 h"),
        ("deaths 7d", 7 * 86_400_000i64, "last 7 days"),
    ] {
        match ctx.db.death_counts_since(now - window) {
            Ok(rows) if rows.is_empty() => {
                add(name, Level::Ok, format!("no sessions ended in the {label}"))
            }
            Ok(rows) => {
                let total: i64 = rows.iter().map(|r| r.1).sum();
                let fast: i64 = rows.iter().map(|r| r.2).sum();
                let parts: Vec<String> = rows
                    .iter()
                    .map(|(c, n, f)| {
                        if *f > 0 {
                            format!("{n} {} ({f} fast)", c.label())
                        } else {
                            format!("{n} {}", c.label())
                        }
                    })
                    .collect();
                let bad = rows.iter().any(|(c, _, _)| !c.is_clean());
                add(
                    name,
                    if bad { Level::Warn } else { Level::Ok },
                    format!(
                        "{total} ended in the {label}: {}{}",
                        parts.join(", "),
                        if fast > 0 {
                            format!("; {fast} within 15 s of starting")
                        } else {
                            String::new()
                        }
                    ),
                );
            }
            Err(e) => add(name, Level::Warn, e.to_string()),
        }
    }
}

/// `[notify]`: what it does, and what keeps it from working (a sound that
/// is not found, no player, no notify-send) as warnings: hooks only log
/// those.
fn notify_checks(
    config: &Config,
    paths: &Paths,
    add: &mut impl FnMut(&'static str, Level, String),
) {
    use crate::core::notify::{self, NotifyEvent};
    let n = &config.notify;
    if n.is_off() {
        add(
            "notify",
            Level::Info,
            "off: no sound, no popup ([notify]; `N` in the TUI)".into(),
        );
        return;
    }
    let mut what = Vec::new();
    if n.desktop {
        if util::which(notify::NOTIFY_SEND).is_some() {
            what.push(format!("popup for {}", util::format_seconds(n.timeout_ms)));
        } else {
            add(
                "notify",
                Level::Warn,
                "[notify] desktop = true, but notify-send is not in PATH (install libnotify)"
                    .into(),
            );
        }
    }
    let mut sounds = false;
    for (label, ev) in [
        ("done", NotifyEvent::Done),
        ("input/error", NotifyEvent::Input),
    ] {
        let Some(spec) = n.sound_for(ev) else {
            continue;
        };
        sounds = true;
        match notify::find_sound(spec, paths) {
            Ok(_) => what.push(format!("{label} sound '{spec}'")),
            Err(e) => add(
                "notify",
                Level::Warn,
                format!("[notify] {label} sound: {e}"),
            ),
        }
    }
    if sounds {
        match notify::player(n) {
            Some(p) if n.player.is_empty() || util::which(&p[0]).is_some() => {
                if n.volume >= 100 {
                    what.push(format!("played with {}", p[0]));
                } else if notify::volume_args(&p[0], n.volume).is_some() {
                    what.push(format!("played with {} at {} %", p[0], n.volume));
                } else {
                    what.push(format!("played with {}", p[0]));
                    add(
                        "notify",
                        Level::Warn,
                        format!(
                            "[notify] volume = {}: {} has no volume option agent-swarm knows \
                             (pw-play, paplay, canberra-gtk-play, ffplay, mpv do), so sounds \
                             play at full volume",
                            n.volume, p[0]
                        ),
                    );
                }
            }
            Some(p) => add(
                "notify",
                Level::Warn,
                format!("[notify] player: {} not found", p[0]),
            ),
            None => add(
                "notify",
                Level::Warn,
                "no sound player found (pw-play, paplay, canberra-gtk-play, ffplay, mpv, aplay); \
                 set [notify] player"
                    .into(),
            ),
        }
    }
    if what.is_empty() {
        return; // (the warnings above say why)
    }
    let events: Vec<&str> = n.events.iter().map(|e| e.as_str()).collect();
    let attached = if n.when_attached {
        ""
    } else {
        ", not for attached sessions"
    };
    add(
        "notify",
        Level::Ok,
        format!("{} (for {}{attached})", what.join(", "), events.join(", ")),
    );
}

fn finish(json: bool, checks: &[Check], metrics: &[Metric]) -> Result<ExitCode> {
    let failed = checks.iter().any(|c| c.level == Level::Fail);
    if json {
        let v = serde_json::json!({ "ok": !failed, "checks": checks, "timings": metrics });
        println!("{}", serde_json::to_string_pretty(&v)?);
    } else {
        for c in checks {
            let tag = match c.level {
                Level::Ok => "ok  ",
                Level::Info => "info",
                Level::Warn => "WARN",
                Level::Fail => "FAIL",
            };
            println!("{tag}  {:<13} {}", c.name, c.message);
        }
        if !metrics.is_empty() {
            println!("\ntimings (all processes, since last reset):");
            let ms = |us: f64| format!("{:.2}", us / 1000.0);
            let rows: Vec<Vec<(String, String)>> = metrics
                .iter()
                .map(|m| {
                    [
                        m.name.clone(),
                        m.count.to_string(),
                        ms(m.mean_us),
                        ms(m.ewma_us),
                        ms(m.max_us as f64),
                        ms(m.last_us as f64),
                    ]
                    .into_iter()
                    .map(|s| (s.clone(), s))
                    .collect()
                })
                .collect();
            print!(
                "{}",
                super::output::table(
                    &["OP", "COUNT", "MEAN ms", "EWMA ms", "MAX ms", "LAST ms"],
                    &rows
                )
            );
        }
    }
    Ok(if failed {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}
