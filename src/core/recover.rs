//! `agent-swarm recover`: restart the sessions that were meant to be
//! running (`desired_running`) but whose tmux session is gone, typically
//! after the tmux server exited or the host rebooted.
//!
//! Rules (no reviver, no loops):
//!
//! * Nothing happens without an explicit user action (`recover`, or the
//!   TUI's recover key). Plain `agent-swarm` never restarts anything.
//! * One attempt per session per invocation, sequentially, with a pause
//!   between starts. Each start is verified: Claude until its first hook
//!   event, other tools until the pane has stayed alive briefly.
//! * A session whose last two launches each died within 15 s of starting
//!   ([`crate::core::death::FAST_DEATH_MS`]) is left stopped and reported.
//! * Claude conversations are resumed (`--resume`), and the "conversation
//!   open in another process" guard of `session start` applies.

use std::time::{Duration, Instant};

use serde::Serialize;

use crate::core::Context;
use crate::core::death::{self, Cause, DeathRecord};
use crate::core::error::{Error, Result};
use crate::core::model::{Session, StatusSource, Tool};
use crate::core::status::PassReport;
use crate::core::tmux::TmuxSnapshot;

/// Options of [`recover`].
#[derive(Debug, Clone)]
pub struct RecoverOptions {
    pub dry_run: bool,
    pub group: Option<String>,
    /// Restart at most this many sessions.
    pub limit: Option<usize>,
    /// Pause between two starts.
    pub spacing: Duration,
    /// How long to wait for a started session to prove it is up.
    pub verify: Duration,
}

impl Default for RecoverOptions {
    fn default() -> Self {
        RecoverOptions {
            dry_run: false,
            group: None,
            limit: None,
            spacing: Duration::from_secs(2),
            verify: Duration::from_secs(10),
        }
    }
}

/// A session `recover` would consider.
#[derive(Debug, Clone, Serialize)]
pub struct Candidate {
    pub session: Session,
    /// The newest death record (what ended the last launch).
    pub last_death: Option<DeathRecord>,
    /// Why it will not be restarted.
    pub skip: Option<String>,
}

/// What happened to one candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Dry run: would be restarted.
    WouldRestart,
    /// Started and verified (Claude reported in; other tools stayed alive).
    Up,
    /// Started, the pane is alive, but Claude sent no hook event in time
    /// (for example a workspace-trust dialog).
    StartedUnconfirmed,
    /// Started but died during verification.
    Died,
    /// `session start` failed (conversation open elsewhere, missing
    /// directory, ...).
    Failed,
    /// Left alone (died fast twice in a row).
    Skipped,
    /// Not attempted: `--limit` reached.
    NotAttempted,
}

/// One line of the report.
#[derive(Debug, Clone, Serialize)]
pub struct RecoverItem {
    pub id: String,
    pub title: String,
    pub outcome: Outcome,
    pub detail: String,
    /// What ended the session's previous launch.
    pub previous_end: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct RecoverReport {
    pub dry_run: bool,
    pub items: Vec<RecoverItem>,
}

impl RecoverReport {
    pub fn count(&self, o: Outcome) -> usize {
        self.items.iter().filter(|i| i.outcome == o).count()
    }
}

/// What the TUI banner shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RecoverSummary {
    /// Sessions `recover` would restart.
    pub count: usize,
    /// At least one of them ended because the tmux server exited or the
    /// host rebooted.
    pub after_server_exit: bool,
}

/// Sessions that should be running but are not: meant to run, not archived,
/// not live, and no live pane on the server. Pure.
pub fn wanted_but_down<'a>(
    sessions: &'a [Session],
    snap: &TmuxSnapshot,
    group: Option<&str>,
) -> Vec<&'a Session> {
    sessions
        .iter()
        .filter(|s| s.desired_running && s.archived_at.is_none() && !s.status.is_live())
        .filter(|s| !snap.pane_live(&s.tmux_session))
        .filter(|s| group.is_none_or(|g| s.group.as_deref() == Some(g)))
        .collect()
}

/// Why a session with these recent deaths (newest first) is not restarted.
pub fn skip_reason(s: &Session, recent: &[DeathRecord]) -> Option<String> {
    (death::consecutive_fast_deaths(recent, s.launch_gen) >= 2).then(|| {
        format!(
            "died within {} s of starting twice in a row; left stopped (see `agent-swarm session show {}`)",
            death::FAST_DEATH_MS / 1000,
            s.short_id()
        )
    })
}

/// Candidates from a pass report (deaths the report recorded or, for a dry
/// pass, would record, are taken into account).
fn candidates_from(
    ctx: &Context,
    report: &PassReport,
    group: Option<&str>,
) -> Result<Vec<Candidate>> {
    // An unreliable view (tmux failed, or a server this process cannot
    // reach still runs sessions) must never lead to a second start.
    let (Some(snap), None) = (&report.snapshot, &report.tmux_error) else {
        return Err(Error::Invalid(format!(
            "tmux is not usable: {}",
            report.tmux_error.as_deref().unwrap_or("unknown error")
        )));
    };
    let down = wanted_but_down(&report.sessions, snap, group);
    let ids: Vec<&str> = down.iter().map(|s| s.id.as_str()).collect();
    let mut recent = ctx.db.recent_deaths(&ids, 2)?;
    // A dry pass did not write its deaths: put them in front.
    for (c, d) in report.deaths() {
        let list = recent.entry(c.session_id.clone()).or_default();
        if list.first().is_none_or(|r| r.launch_gen != d.launch_gen) {
            list.insert(
                0,
                DeathRecord {
                    id: 0,
                    session_id: c.session_id.clone(),
                    launch_gen: d.launch_gen,
                    cause: d.verdict.cause,
                    exit_status: d.verdict.exit_status,
                    exit_signal: d.verdict.exit_signal,
                    started_at: d.started_at,
                    died_at: d.verdict.died_at,
                    detected_at: snap.taken_at_ms,
                    uptime_ms: d.verdict.uptime_ms,
                    fast: d.verdict.fast,
                    summary: d.verdict.summary.clone(),
                    tail: None,
                    unit: d.unit.clone(),
                    server_unit: d.server_unit.clone(),
                },
            );
        }
    }
    Ok(down
        .into_iter()
        .map(|s| {
            let deaths = recent.remove(&s.id).unwrap_or_default();
            Candidate {
                skip: skip_reason(s, &deaths),
                last_death: deaths.into_iter().next(),
                session: s.clone(),
            }
        })
        .collect())
}

/// What `recover` would restart (runs a status pass first; a dry pass when
/// `dry_run`, which writes nothing).
pub fn candidates(ctx: &Context, group: Option<&str>, dry_run: bool) -> Result<Vec<Candidate>> {
    let report = if dry_run {
        ctx.status_pass_dry()?
    } else {
        ctx.status_engine().pass()?
    };
    candidates_from(ctx, &report, group)
}

/// Banner data for a pass report (cheap: one small query, and only when
/// something is down).
pub fn summary(ctx: &Context, report: &PassReport, group: Option<&str>) -> Result<RecoverSummary> {
    let (Some(snap), None) = (&report.snapshot, &report.tmux_error) else {
        return Ok(RecoverSummary::default());
    };
    if wanted_but_down(&report.sessions, snap, group).is_empty() {
        return Ok(RecoverSummary::default());
    }
    let cands = candidates_from(ctx, report, group)?;
    let ok: Vec<&Candidate> = cands.iter().filter(|c| c.skip.is_none()).collect();
    Ok(RecoverSummary {
        count: ok.len(),
        after_server_exit: ok.iter().any(|c| {
            c.last_death
                .as_ref()
                .is_some_and(|d| matches!(d.cause, Cause::ServerGone | Cause::HostRebooted))
        }),
    })
}

/// Restart every candidate once, sequentially; `progress` is called after
/// each one. Never loops: a session is attempted at most once.
pub fn recover(
    ctx: &Context,
    opts: &RecoverOptions,
    progress: &mut dyn FnMut(&RecoverItem),
) -> Result<RecoverReport> {
    let cands = candidates(ctx, opts.group.as_deref(), opts.dry_run)?;
    let mut report = RecoverReport {
        dry_run: opts.dry_run,
        items: Vec::new(),
    };
    let mut attempted = 0usize;
    for c in cands {
        let s = &c.session;
        let previous_end = c.last_death.as_ref().map(|d| d.summary.clone());
        let item = |outcome: Outcome, detail: String| RecoverItem {
            id: s.id.clone(),
            title: s.title.clone(),
            outcome,
            detail,
            previous_end: previous_end.clone(),
        };
        let it = if let Some(why) = &c.skip {
            item(Outcome::Skipped, why.clone())
        } else if opts.limit.is_some_and(|l| attempted >= l) {
            item(Outcome::NotAttempted, "--limit reached".into())
        } else if opts.dry_run {
            attempted += 1;
            let how = match &s.tool {
                Tool::Claude if s.fork_from.is_some() => "forks its source's Claude conversation",
                Tool::Claude if s.tool_resumable && s.tool_session_id.is_some() => {
                    "resumes its Claude conversation"
                }
                Tool::Claude => "starts a new Claude conversation",
                _ => "starts again",
            };
            item(Outcome::WouldRestart, how.into())
        } else {
            if attempted > 0 && !opts.spacing.is_zero() {
                std::thread::sleep(opts.spacing);
            }
            attempted += 1;
            log::info!("recover: starting {} ({})", s.title, s.short_id());
            match ctx.start_session(&s.id) {
                Err(e) => item(Outcome::Failed, e.to_string()),
                Ok(started) => {
                    let (o, d) = verify(ctx, &started, opts.verify)?;
                    item(o, d)
                }
            }
        };
        progress(&it);
        report.items.push(it);
    }
    Ok(report)
}

/// Wait until a just-started session proves it is up, or dies.
fn verify(ctx: &Context, started: &Session, window: Duration) -> Result<(Outcome, String)> {
    let deadline = Instant::now() + window;
    let launch_gen = started.launch_gen;
    let alive_for = Duration::from_millis(1_500).min(window);
    let t0 = Instant::now();
    loop {
        let report = ctx.status_engine().pass()?;
        let s = report
            .sessions
            .iter()
            .find(|x| x.id == started.id)
            .cloned()
            .ok_or_else(|| Error::SessionNotFound(started.id.clone()))?;
        if s.launch_gen != launch_gen {
            return Ok((Outcome::Up, "relaunched by someone else meanwhile".into()));
        }
        if !s.launch_open() {
            let deaths = ctx.db.deaths_for(&s.id, 2)?;
            let what = deaths
                .first()
                .map(|d| d.summary.clone())
                .unwrap_or_else(|| s.status_detail.clone().unwrap_or_default());
            let twice = death::consecutive_fast_deaths(&deaths, launch_gen) >= 2;
            let detail = if twice {
                format!("{what}; died fast twice in a row, left stopped")
            } else {
                what
            };
            return Ok((Outcome::Died, detail));
        }
        let pane_alive = report
            .snapshot
            .as_ref()
            .is_some_and(|sn| sn.pane_live(&s.tmux_session));
        match s.tool {
            Tool::Claude if s.status_source == StatusSource::Hook => {
                return Ok((
                    Outcome::Up,
                    format!(
                        "{} ({})",
                        s.status,
                        s.status_detail.as_deref().unwrap_or("hook")
                    ),
                ));
            }
            Tool::Claude => {}
            _ if pane_alive && t0.elapsed() >= alive_for => {
                return Ok((Outcome::Up, format!("{} (pane alive)", s.status)));
            }
            _ => {}
        }
        if Instant::now() >= deadline {
            return Ok(if pane_alive {
                match s.tool {
                    Tool::Claude => (
                        Outcome::StartedUnconfirmed,
                        format!(
                            "running, but no Claude hook event within {} s (trust dialog?)",
                            window.as_secs()
                        ),
                    ),
                    _ => (Outcome::Up, format!("{} (pane alive)", s.status)),
                }
            } else {
                (Outcome::StartedUnconfirmed, "pane not visible yet".into())
            });
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Counts of a report for a one-line summary.
pub fn report_line(r: &RecoverReport) -> String {
    let mut parts: Vec<String> = Vec::new();
    let n = |o: Outcome| r.count(o);
    if r.dry_run {
        parts.push(format!("{} would be restarted", n(Outcome::WouldRestart)));
    } else {
        parts.push(format!("{} up", n(Outcome::Up)));
        if n(Outcome::StartedUnconfirmed) > 0 {
            parts.push(format!(
                "{} started, unconfirmed",
                n(Outcome::StartedUnconfirmed)
            ));
        }
        if n(Outcome::Died) > 0 {
            parts.push(format!("{} died again", n(Outcome::Died)));
        }
        if n(Outcome::Failed) > 0 {
            parts.push(format!("{} failed", n(Outcome::Failed)));
        }
    }
    if n(Outcome::Skipped) > 0 {
        parts.push(format!(
            "{} left stopped (died fast twice)",
            n(Outcome::Skipped)
        ));
    }
    if n(Outcome::NotAttempted) > 0 {
        parts.push(format!("{} over --limit", n(Outcome::NotAttempted)));
    }
    parts.join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::db::tests::sample;
    use crate::core::model::Status;
    use crate::core::tmux::PaneInfo;

    fn rec(g: i64, fast: bool) -> DeathRecord {
        DeathRecord {
            id: g,
            session_id: "s".into(),
            launch_gen: g,
            cause: Cause::ServerGone,
            exit_status: None,
            exit_signal: None,
            started_at: None,
            died_at: None,
            detected_at: 0,
            uptime_ms: None,
            fast,
            summary: String::new(),
            tail: None,
            unit: None,
            server_unit: None,
        }
    }

    #[test]
    fn who_is_wanted_but_down() {
        let mut a = sample("a", "a");
        a.desired_running = true;
        let mut b = sample("b", "b"); // not wanted
        b.desired_running = false;
        let mut c = sample("c", "c"); // wanted, archived
        c.desired_running = true;
        c.archived_at = Some(1);
        let mut d = sample("d", "d"); // wanted, live
        d.desired_running = true;
        d.status = Status::Idle;
        let mut e = sample("e", "e"); // wanted, stopped row, but tmux alive
        e.desired_running = true;
        let mut f = sample("f", "f"); // wanted, other group
        f.desired_running = true;
        f.group = Some("g".into());
        let all = vec![a, b, c, d, e, f];
        let mut snap = TmuxSnapshot::default();
        snap.sessions.insert(
            "as-e".into(),
            PaneInfo {
                session_name: "as-e".into(),
                window_index: 0,
                pane_index: 0,
                pane_id: "%1".into(),
                pid: Some(1),
                dead: false,
                dead_status: None,
                dead_signal: None,
                dead_time: None,
                current_command: "sh".into(),
                current_path: "/".into(),
                activity: 0,
                attached: 0,
                width: 1,
                height: 1,
                pane_count: 1,
            },
        );
        let ids = |g: Option<&str>| -> Vec<String> {
            wanted_but_down(&all, &snap, g)
                .iter()
                .map(|s| s.id.clone())
                .collect()
        };
        assert_eq!(ids(None), vec!["a", "f"]);
        assert_eq!(ids(Some("g")), vec!["f"]);
    }

    #[test]
    fn two_fast_deaths_in_a_row_are_left_alone() {
        let mut s = sample("s", "s");
        s.launch_gen = 5;
        assert!(skip_reason(&s, &[rec(5, true), rec(4, true)]).is_some());
        assert!(skip_reason(&s, &[rec(5, true), rec(4, false)]).is_none());
        assert!(skip_reason(&s, &[rec(5, true)]).is_none());
        assert!(skip_reason(&s, &[rec(5, false), rec(4, true)]).is_none());
        // gen 4 ended another way (no record): not "in a row"
        assert!(skip_reason(&s, &[rec(5, true), rec(3, true)]).is_none());
    }

    #[test]
    fn report_lines() {
        let mk = |o: Outcome| RecoverItem {
            id: "x".into(),
            title: "x".into(),
            outcome: o,
            detail: String::new(),
            previous_end: None,
        };
        let r = RecoverReport {
            dry_run: false,
            items: vec![
                mk(Outcome::Up),
                mk(Outcome::Up),
                mk(Outcome::Died),
                mk(Outcome::Skipped),
            ],
        };
        assert_eq!(
            report_line(&r),
            "2 up, 1 died again, 1 left stopped (died fast twice)"
        );
        let r = RecoverReport {
            dry_run: true,
            items: vec![mk(Outcome::WouldRestart), mk(Outcome::NotAttempted)],
        };
        assert_eq!(report_line(&r), "1 would be restarted, 1 over --limit");
    }
}
