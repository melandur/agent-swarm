//! Garbage collection of runtime artifacts.
//!
//! Every artifact is keyed by session id and removed together with its
//! session; `gc` catches anything left behind by crashes:
//!
//! * `<data>/runtime/<id>/` directories whose session no longer exists;
//! * tmux sessions on *our* socket named `as-*` that no session row owns
//!   (full gc only — never sessions with other names);
//! * leftover `as-send-*` paste buffers (full gc only);
//! * the event log beyond the newest [`EVENTS_KEEP`] rows.
//!
//! [`cheap`] runs the filesystem/DB part at most once per
//! [`CHEAP_INTERVAL_MS`] and is called at startup of interactive commands.

use std::collections::HashSet;
use std::path::PathBuf;

use serde::Serialize;

use crate::core::Context;
use crate::core::error::Result;
use crate::core::util::now_ms;

pub const EVENTS_KEEP: i64 = 10_000;
pub const TMUX_SESSION_PREFIX: &str = "as-";
pub const SEND_BUFFER_PREFIX: &str = "as-send-";
pub const CHEAP_INTERVAL_MS: i64 = 3_600_000;
const META_LAST_GC: &str = "last_gc_at";

#[derive(Debug, Clone, Copy, Default)]
pub struct GcOptions {
    pub dry_run: bool,
    /// Also clean tmux (orphan sessions and paste buffers).
    pub tmux: bool,
}

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct GcReport {
    pub dry_run: bool,
    pub runtime_dirs: Vec<String>,
    pub tmux_sessions: Vec<String>,
    pub tmux_buffers: Vec<String>,
    pub events_pruned: usize,
    /// Non-fatal problems encountered.
    pub errors: Vec<String>,
}

impl GcReport {
    pub fn total(&self) -> usize {
        self.runtime_dirs.len()
            + self.tmux_sessions.len()
            + self.tmux_buffers.len()
            + self.events_pruned
    }
}

/// Runtime directories without a session row.
pub fn orphan_runtime_dirs(ctx: &Context, known: &HashSet<String>) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(ctx.paths.runtime_root()) else {
        return Vec::new();
    };
    rd.filter_map(|e| e.ok())
        .filter(|e| !known.contains(&*e.file_name().to_string_lossy()))
        .map(|e| e.path())
        .collect()
}

/// tmux sessions with our prefix that no row owns (one tmux call).
pub fn orphan_tmux_sessions(ctx: &Context) -> Result<Vec<String>> {
    let owned: HashSet<String> = ctx
        .db
        .list_sessions(true)?
        .into_iter()
        .map(|s| s.tmux_session)
        .collect();
    Ok(ctx
        .tmux
        .list_session_names()?
        .into_iter()
        .filter(|n| n.starts_with(TMUX_SESSION_PREFIX) && !owned.contains(n))
        .collect())
}

/// Full garbage collection.
pub fn run(ctx: &Context, opts: GcOptions) -> Result<GcReport> {
    let mut report = GcReport {
        dry_run: opts.dry_run,
        ..GcReport::default()
    };
    let known: HashSet<String> = ctx.db.session_ids()?.into_iter().collect();
    for dir in orphan_runtime_dirs(ctx, &known) {
        report.runtime_dirs.push(dir.to_string_lossy().into_owned());
        if !opts.dry_run {
            let r = if dir.is_dir() {
                std::fs::remove_dir_all(&dir)
            } else {
                std::fs::remove_file(&dir)
            };
            if let Err(e) = r {
                report
                    .errors
                    .push(format!("removing {}: {e}", dir.display()));
            }
        }
    }
    if opts.tmux {
        match orphan_tmux_sessions(ctx) {
            Ok(names) => {
                for n in names {
                    if !opts.dry_run {
                        if let Err(e) = ctx.tmux.kill_session(&n) {
                            report.errors.push(format!("killing tmux session {n}: {e}"));
                            continue;
                        }
                        log::info!("gc: killed orphan tmux session {n}");
                    }
                    report.tmux_sessions.push(n);
                }
            }
            Err(e) => report.errors.push(format!("listing tmux sessions: {e}")),
        }
        match ctx.tmux.list_buffers() {
            Ok(bufs) => {
                for b in bufs
                    .into_iter()
                    .filter(|b| b.starts_with(SEND_BUFFER_PREFIX))
                {
                    if !opts.dry_run {
                        if let Err(e) = ctx.tmux.delete_buffer(&b) {
                            report.errors.push(format!("deleting buffer {b}: {e}"));
                            continue;
                        }
                    }
                    report.tmux_buffers.push(b);
                }
            }
            Err(e) => report.errors.push(format!("listing tmux buffers: {e}")),
        }
    }
    if opts.dry_run {
        let total = ctx.db.event_count()?;
        report.events_pruned = usize::try_from((total - EVENTS_KEEP).max(0)).unwrap_or(0);
    } else {
        report.events_pruned = ctx.db.prune_events(EVENTS_KEEP)?;
        ctx.db.set_meta(META_LAST_GC, &now_ms().to_string())?;
    }
    if report.total() > 0 {
        log::info!(
            "gc{}: {} runtime dirs, {} tmux sessions, {} buffers, {} events",
            if opts.dry_run { " (dry run)" } else { "" },
            report.runtime_dirs.len(),
            report.tmux_sessions.len(),
            report.tmux_buffers.len(),
            report.events_pruned
        );
    }
    Ok(report)
}

/// Rate-limited filesystem/DB-only gc for startup. Returns `None` when it
/// ran recently.
pub fn cheap(ctx: &Context) -> Result<Option<GcReport>> {
    let last: i64 = ctx
        .db
        .get_meta(META_LAST_GC)?
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    if now_ms() - last < CHEAP_INTERVAL_MS {
        return Ok(None);
    }
    run(
        ctx,
        GcOptions {
            dry_run: false,
            tmux: false,
        },
    )
    .map(Some)
}
