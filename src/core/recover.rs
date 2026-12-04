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
    /// Only this group (exactly as `-g <group>` always meant).
    pub group: Option<String>,
    /// Only these groups (`recover -g a -g b`; `""` is the ungrouped
    /// sessions, as in `api snapshot --group`). With `group` as well: the
    /// sessions of any of them. Neither: every session.
    pub groups: Vec<String>,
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
            groups: Vec::new(),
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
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
    /// Read back from another machine's report (`tui::remote_actions`):
    /// an outcome word this version does not know (a newer agent-swarm
    /// there). Never written by this version; neither success nor failure.
    #[serde(other)]
    Unknown,
}

/// One line of the report (read back by another machine's TUI: see
/// `tui::remote_actions`).
#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct RecoverItem {
    pub id: String,
    pub title: String,
    pub outcome: Outcome,
    pub detail: String,
    /// What ended the session's previous launch.
    pub previous_end: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, serde::Deserialize)]
#[serde(default)]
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, serde::Deserialize)]
#[serde(default)]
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
    wanted_but_down_where(sessions, snap, &in_group(group))
}

/// [`wanted_but_down`] among the sessions `keep` accepts. Pure.
pub fn wanted_but_down_where<'a>(
    sessions: &'a [Session],
    snap: &TmuxSnapshot,
    keep: &dyn Fn(&Session) -> bool,
) -> Vec<&'a Session> {
    sessions
        .iter()
        .filter(|s| s.desired_running && s.archived_at.is_none() && !s.status.is_live())
        .filter(|s| !snap.pane_live(&s.tmux_session))
        .filter(|s| keep(s))
        .collect()
}

/// The filter of a `-g <group>` option (`None`: every session).
fn in_group(group: Option<&str>) -> impl Fn(&Session) -> bool + '_ {
    move |s: &Session| group.is_none_or(|g| s.group.as_deref() == Some(g))
}

/// The filter of repeated `-g` options: a session in any of `groups`
/// (`""`: no group; names are compared trimmed, as
/// [`crate::core::api::GroupSelection`] does); none given: every session.
pub fn in_groups(groups: &[String]) -> impl Fn(&Session) -> bool + '_ {
    move |s: &Session| {
        groups.is_empty() || {
            let g = s.group.as_deref().unwrap_or("").trim();
            groups.iter().any(|x| x.trim() == g)
        }
    }
}

impl RecoverOptions {
    /// `group` and `groups` together (empty: every session).
    pub fn chosen_groups(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::with_capacity(self.groups.len() + 1);
        for g in self.group.iter().chain(&self.groups) {
            let g = g.trim().to_string();
            if !out.contains(&g) {
                out.push(g);
            }
        }
        out
    }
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
    keep: &dyn Fn(&Session) -> bool,
) -> Result<Vec<Candidate>> {
    // An unreliable view (tmux failed, or a server this process cannot
    // reach still runs sessions) must never lead to a second start.
    let (Some(snap), None) = (&report.snapshot, &report.tmux_error) else {
        return Err(Error::Invalid(format!(
            "tmux is not usable: {}",
            report.tmux_error.as_deref().unwrap_or("unknown error")
        )));
    };
    let down = wanted_but_down_where(&report.sessions, snap, keep);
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
    candidates_from(ctx, &report, &in_group(group))
}

/// [`candidates`] in any of `groups` (see [`in_groups`]; empty: every
/// session).
pub fn candidates_in(ctx: &Context, groups: &[String], dry_run: bool) -> Result<Vec<Candidate>> {
    let report = if dry_run {
        ctx.status_pass_dry()?
    } else {
        ctx.status_engine().pass()?
    };
    candidates_from(ctx, &report, &in_groups(groups))
}

/// Banner data for a pass report (cheap: one small query, and only when
/// something is down).
pub fn summary(ctx: &Context, report: &PassReport, group: Option<&str>) -> Result<RecoverSummary> {
    summary_where(ctx, report, &in_group(group))
}

/// [`summary`] among the sessions `keep` accepts (the groups of a machine
/// shown on another one, see [`crate::core::api`]).
pub fn summary_where(
    ctx: &Context,
    report: &PassReport,
    keep: &dyn Fn(&Session) -> bool,
) -> Result<RecoverSummary> {
    let (Some(snap), None) = (&report.snapshot, &report.tmux_error) else {
        return Ok(RecoverSummary::default());
    };
    if wanted_but_down_where(&report.sessions, snap, keep).is_empty() {
        return Ok(RecoverSummary::default());
    }
    let cands = candidates_from(ctx, report, keep)?;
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
    let cands = candidates_in(ctx, &opts.chosen_groups(), opts.dry_run)?;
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
    report_line_with(r, &|n| format!("{n} over --limit"))
}

/// [`report_line`] with the sessions not attempted worded by
/// `not_attempted` (given their number, at least 1).
pub fn report_line_with(r: &RecoverReport, not_attempted: &dyn Fn(usize) -> String) -> String {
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
    if n(Outcome::Unknown) > 0 {
        parts.push(format!(
            "{} with an outcome this version does not know",
            n(Outcome::Unknown)
        ));
    }
    if n(Outcome::NotAttempted) > 0 {
        parts.push(not_attempted(n(Outcome::NotAttempted)));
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
    fn several_groups_and_the_ungrouped_ones() {
        let mut all = Vec::new();
        for (id, g) in [("a", Some("work")), ("b", Some("other")), ("c", None)] {
            let mut s = sample(id, id);
            s.desired_running = true;
            s.group = g.map(str::to_string);
            all.push(s);
        }
        let snap = TmuxSnapshot::default();
        let ids = |groups: &[&str]| -> Vec<String> {
            let groups: Vec<String> = groups.iter().map(|g| g.to_string()).collect();
            wanted_but_down_where(&all, &snap, &in_groups(&groups))
                .iter()
                .map(|s| s.id.clone())
                .collect()
        };
        // none: every session
        assert_eq!(ids(&[]), ["a", "b", "c"]);
        // one: exactly what the single-group filter of `-g work` gives
        let old: Vec<String> = wanted_but_down(&all, &snap, Some("work"))
            .iter()
            .map(|s| s.id.clone())
            .collect();
        assert_eq!(ids(&["work"]), old);
        assert_eq!(ids(&["work"]), ["a"]);
        // "" is the ungrouped sessions; several: any of them
        assert_eq!(ids(&[""]), ["c"]);
        assert_eq!(ids(&["work", ""]), ["a", "c"]);
        assert_eq!(ids(&["work", "other", ""]), ["a", "b", "c"]);
        // names compared trimmed, as `api snapshot --group` does
        assert_eq!(ids(&[" other "]), ["b"]);
        // a group nobody is in: nothing
        assert!(ids(&["nope"]).is_empty());
    }

    #[test]
    fn chosen_groups_join_group_and_groups() {
        let mut o = RecoverOptions::default();
        assert!(o.chosen_groups().is_empty());
        o.group = Some("a".into());
        assert_eq!(o.chosen_groups(), ["a"]);
        o.groups = vec!["b".into(), " a ".into(), String::new(), String::new()];
        assert_eq!(o.chosen_groups(), ["a", "b", ""]);
        o.group = None;
        assert_eq!(o.chosen_groups(), ["b", "a", ""]);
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
        assert_eq!(
            report_line_with(&r, &|n| format!("{n} left")),
            "1 would be restarted, 1 left"
        );
    }

    /// Review X3: another machine's report may carry an outcome word this
    /// version does not know; it is read as `Unknown`, nothing else fails.
    #[test]
    fn an_unknown_outcome_word_is_read_as_unknown() {
        let o: Outcome = serde_json::from_str("\"teleported\"").unwrap();
        assert_eq!(o, Outcome::Unknown);
        for (word, o) in [
            ("would_restart", Outcome::WouldRestart),
            ("up", Outcome::Up),
            ("started_unconfirmed", Outcome::StartedUnconfirmed),
            ("died", Outcome::Died),
            ("failed", Outcome::Failed),
            ("skipped", Outcome::Skipped),
            ("not_attempted", Outcome::NotAttempted),
        ] {
            let json = format!("\"{word}\"");
            assert_eq!(serde_json::from_str::<Outcome>(&json).unwrap(), o);
            // what this version writes is unchanged
            assert_eq!(serde_json::to_string(&o).unwrap(), json);
        }
        // not a word at all: still an error
        assert!(serde_json::from_str::<Outcome>("5").is_err());
        let item: RecoverItem = serde_json::from_str(
            r#"{"id": "a", "title": "t", "outcome": "new_word", "detail": "", "previous_end": null}"#,
        )
        .unwrap();
        assert_eq!(item.outcome, Outcome::Unknown);
        let r = RecoverReport {
            dry_run: false,
            items: vec![item.clone(), item],
        };
        assert_eq!(
            report_line(&r),
            "0 up, 2 with an outcome this version does not know"
        );
    }
}
