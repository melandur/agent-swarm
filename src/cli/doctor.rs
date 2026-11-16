//! `agent-swarm doctor`.

use std::collections::HashSet;
use std::process::ExitCode;

use anyhow::Result;
use serde::Serialize;

use crate::core::config::Config;
use crate::core::model::Tool;
use crate::core::paths::Paths;
use crate::core::{Context, gc, util};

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
            config.log.max_files + 1
        ),
    );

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
        }
        Err(e) => add("status pass", Level::Fail, e.to_string()),
    }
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
            println!("{tag}  {:<12} {}", c.name, c.message);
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
