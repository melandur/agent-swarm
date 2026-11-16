//! The status engine.
//!
//! A pass is: one DB read (all sessions) → one `tmux list-panes -a` →
//! [`reconcile`] (a pure function) → one short write transaction containing
//! only the rows whose status (or, rarely, activity timestamp) changed.
//! Each write is a compare-and-set on `status_rev`, so a concurrent hook or
//! user action that changed the row after our read always wins and the next
//! pass re-evaluates.
//!
//! Liveness facts (tmux) vs. reported status (Claude hooks):
//!
//! * tmux session missing → `stopped` (exactly once; never respawned).
//! * pane dead (the program exited with a failure and `remain-on-exit failed`
//!   kept the pane) → `error` with the exit status; a clean exit → `stopped`.
//! * pane alive:
//!   * shell: foreground command is a shell → `idle`, else `running`;
//!   * custom tool: window activity within the last few seconds → `running`,
//!     else `idle`;
//!   * claude: hooks are authoritative. Two fallbacks: still `starting` with
//!     no hook after a timeout → `waiting` (e.g. the workspace-trust dialog
//!     holds hooks back), and `running` with no pane output for a while →
//!     `idle` (an interrupted turn fires no Stop hook).
//!   * a `stopped` row whose tmux session is alive (e.g. a crash between
//!     creating the tmux session and updating the DB) is adopted after a
//!     grace period.

use std::time::{Duration, Instant};

use rusqlite::{Transaction, params};

use crate::core::db::{self, Db, PendingWake};
use crate::core::error::Result;
use crate::core::model::{Session, Status, StatusSource, Tool};
use crate::core::perf;
use crate::core::tmux::{PaneInfo, Tmux, TmuxSnapshot, is_shell_command};
use crate::core::util::{now_ms, short_id, truncate};

/// Tunables for [`reconcile`]. Defaults are what the CLI and TUI use.
#[derive(Debug, Clone, PartialEq)]
pub struct ReconcileOptions {
    /// A `starting` session whose tmux session is not visible yet is left
    /// alone for this long (start writes the DB before creating tmux).
    pub starting_grace_ms: i64,
    /// Claude still `starting` with a live pane after this → `waiting`.
    pub claude_ready_timeout_ms: i64,
    /// Claude `running` but no pane output for this long → `idle`.
    pub claude_stale_running_ms: i64,
    /// A `stopped` row with a live tmux session is adopted after this.
    pub adopt_grace_ms: i64,
    /// Custom tools: pane activity within this window → `running`.
    pub activity_window_ms: i64,
    /// Only persist `last_activity_at` when it advanced by at least this
    /// much (keeps passes write-free for steady sessions).
    pub activity_write_ms: i64,
}

impl Default for ReconcileOptions {
    fn default() -> Self {
        ReconcileOptions {
            starting_grace_ms: 5_000,
            claude_ready_timeout_ms: 15_000,
            claude_stale_running_ms: 30_000,
            adopt_grace_ms: 5_000,
            activity_window_ms: 3_000,
            activity_write_ms: 30_000,
        }
    }
}

/// One row update computed by [`reconcile`].
#[derive(Debug, Clone, PartialEq)]
pub struct Change {
    pub session_id: String,
    pub title: String,
    pub parent_id: Option<String>,
    /// `status_rev` the row had when read (compare-and-set key).
    pub expected_rev: i64,
    pub from: Status,
    /// New status; `None` for an activity-only update.
    pub to: Option<Status>,
    pub detail: Option<String>,
    /// New `last_activity_at` (ms), if it should be written.
    pub last_activity_at: Option<i64>,
}

/// Derive the status of a live pane for tools without hooks.
fn derived_live_status(tool: &Tool, pane: &PaneInfo, now: i64, opts: &ReconcileOptions) -> Status {
    match tool {
        Tool::Shell => {
            if is_shell_command(&pane.current_command) {
                Status::Idle
            } else {
                Status::Running
            }
        }
        Tool::Custom(_) => {
            if now - pane.activity * 1000 <= opts.activity_window_ms {
                Status::Running
            } else {
                Status::Idle
            }
        }
        Tool::Claude => Status::Idle,
    }
}

/// Pure reconciliation of DB rows against a tmux snapshot.
pub fn reconcile(
    rows: &[Session],
    snap: &TmuxSnapshot,
    now: i64,
    opts: &ReconcileOptions,
) -> Vec<Change> {
    let mut out = Vec::new();
    for row in rows {
        let pane = snap.get(&row.tmux_session);
        let age = now - row.status_updated_at;
        let target: Option<(Status, Option<String>)> = match pane {
            None => match row.status {
                Status::Stopped | Status::Error => None,
                Status::Starting if age < opts.starting_grace_ms => None,
                _ => Some((Status::Stopped, Some("tmux session gone".into()))),
            },
            Some(p) if p.dead => {
                let code = p.dead_status.unwrap_or(0);
                let (st, detail) = if code == 0 {
                    (Status::Stopped, "process exited".to_string())
                } else {
                    (Status::Error, format!("process exited with status {code}"))
                };
                (row.status != st).then_some((st, Some(detail)))
            }
            Some(p) => match row.status {
                Status::Stopped => (age >= opts.adopt_grace_ms).then(|| {
                    (
                        derived_live_status(&row.tool, p, now, opts),
                        Some("adopted live tmux session".into()),
                    )
                }),
                Status::Error if row.status_source == StatusSource::Tmux => {
                    (age >= opts.adopt_grace_ms).then(|| {
                        (
                            derived_live_status(&row.tool, p, now, opts),
                            Some("adopted live tmux session".into()),
                        )
                    })
                }
                Status::Error => None,
                current => match &row.tool {
                    Tool::Shell | Tool::Custom(_) => {
                        let d = derived_live_status(&row.tool, p, now, opts);
                        (d != current).then_some((d, None))
                    }
                    Tool::Claude => {
                        if current == Status::Starting && age >= opts.claude_ready_timeout_ms {
                            Some((
                                Status::Waiting,
                                Some("no hook events yet; claude may be waiting for input (e.g. workspace trust)".into()),
                            ))
                        } else if current == Status::Running
                            && age >= opts.claude_stale_running_ms
                            && now - p.activity * 1000 >= opts.claude_stale_running_ms
                        {
                            Some((
                                Status::Idle,
                                Some("no output for a while (interrupted?)".into()),
                            ))
                        } else {
                            None
                        }
                    }
                },
            },
        };

        let pane_activity_ms = pane
            .filter(|p| !p.dead && p.activity > 0)
            .map(|p| p.activity * 1000);
        let prev_activity = row.last_activity_at.unwrap_or(0);
        match target {
            Some((to, detail)) => out.push(Change {
                session_id: row.id.clone(),
                title: row.title.clone(),
                parent_id: row.parent_id.clone(),
                expected_rev: row.status_rev,
                from: row.status,
                to: Some(to),
                detail,
                last_activity_at: pane_activity_ms.filter(|a| *a > prev_activity),
            }),
            None => {
                if let Some(a) = pane_activity_ms {
                    if a >= prev_activity + opts.activity_write_ms {
                        out.push(Change {
                            session_id: row.id.clone(),
                            title: row.title.clone(),
                            parent_id: row.parent_id.clone(),
                            expected_rev: row.status_rev,
                            from: row.status,
                            to: None,
                            detail: None,
                            last_activity_at: Some(a),
                        });
                    }
                }
            }
        }
    }
    out
}

/// Apply changes with compare-and-set; returns the changes that applied.
pub fn apply_changes_tx(tx: &Transaction<'_>, changes: &[Change], now: i64) -> Result<Vec<Change>> {
    let mut applied = Vec::with_capacity(changes.len());
    for c in changes {
        let n = match c.to {
            Some(to) => tx
                .prepare_cached(
                    "UPDATE sessions SET status = ?3, status_source = 'tmux', status_detail = ?4, \
                     status_updated_at = ?5, status_rev = status_rev + 1, \
                     last_activity_at = COALESCE(?6, last_activity_at) \
                     WHERE id = ?1 AND status_rev = ?2",
                )?
                .execute(params![
                    c.session_id,
                    c.expected_rev,
                    to.as_str(),
                    c.detail,
                    now,
                    c.last_activity_at
                ])?,
            None => tx
                .prepare_cached(
                    "UPDATE sessions SET last_activity_at = ?3 WHERE id = ?1 AND status_rev = ?2",
                )?
                .execute(params![c.session_id, c.expected_rev, c.last_activity_at])?,
        };
        if n == 0 {
            log::debug!(
                "status change for {} skipped: row changed concurrently",
                short_id(&c.session_id)
            );
            continue;
        }
        if let Some(to) = c.to {
            db::insert_event_tx(
                tx,
                Some(&c.session_id),
                &format!("status:{to}"),
                c.detail.as_deref(),
                now,
            )?;
            log::info!(
                "session {} ({}) {} -> {}{}",
                short_id(&c.session_id),
                c.title,
                c.from,
                to,
                c.detail
                    .as_deref()
                    .map(|d| format!(" ({d})"))
                    .unwrap_or_default()
            );
            if let Some(parent) = &c.parent_id {
                if matches!(to, Status::Stopped | Status::Error) {
                    let body = format!(
                        "child {} ({}) is {}{}",
                        c.title,
                        short_id(&c.session_id),
                        to,
                        c.detail
                            .as_deref()
                            .map(|d| format!(": {d}"))
                            .unwrap_or_default()
                    );
                    // The parent may have been removed concurrently; the FK
                    // would reject the insert, so check first.
                    let exists: bool = tx
                        .prepare_cached("SELECT EXISTS(SELECT 1 FROM sessions WHERE id = ?1)")?
                        .query_row([parent], |r| r.get(0))?;
                    if exists {
                        let notice = match c.detail.as_deref() {
                            Some(d) => format!("{to} {d}"),
                            None => to.as_str().to_string(),
                        };
                        db::insert_inbox_notice_tx(
                            tx,
                            parent,
                            Some(&c.session_id),
                            to.as_str(),
                            &body,
                            Some(&notice),
                            now,
                        )?;
                    }
                }
            }
        }
        applied.push(c.clone());
    }
    Ok(applied)
}

/// Result of one status pass.
#[derive(Debug, Clone)]
pub struct PassReport {
    /// All sessions (including archived) with the applied changes folded in.
    pub sessions: Vec<Session>,
    /// Changes that were actually written.
    pub changes: Vec<Change>,
    /// The tmux snapshot (None when tmux failed; then no changes are made).
    pub snapshot: Option<TmuxSnapshot>,
    /// Set when the tmux call failed (timeout, missing binary, ...).
    pub tmux_error: Option<String>,
    pub elapsed: Duration,
}

/// Runs status passes against one DB connection and tmux socket.
pub struct StatusEngine<'a> {
    db: &'a Db,
    tmux: &'a Tmux,
    opts: ReconcileOptions,
}

impl<'a> StatusEngine<'a> {
    pub fn new(db: &'a Db, tmux: &'a Tmux, opts: ReconcileOptions) -> StatusEngine<'a> {
        StatusEngine { db, tmux, opts }
    }

    /// One pass. The DB is read *before* tmux so the snapshot is never older
    /// than the rows it is compared with. Archived sessions are not
    /// reconciled (they stay as they are), but are part of the report.
    pub fn pass(&self) -> Result<PassReport> {
        self.run(true)
    }

    /// A pass that writes nothing: `changes` are the changes a real pass
    /// would try to apply (folded into `sessions`), no inbox items are
    /// posted. Used by `doctor`.
    pub fn dry_pass(&self) -> Result<PassReport> {
        self.run(false)
    }

    fn run(&self, write: bool) -> Result<PassReport> {
        let t = Instant::now();
        let mut rows = self.db.list_sessions(true)?;
        let snap = match self.tmux.list_panes() {
            Ok(s) => s,
            Err(e) => {
                log::warn!("status pass: tmux unavailable, keeping stored statuses: {e}");
                return Ok(PassReport {
                    sessions: rows,
                    changes: Vec::new(),
                    snapshot: None,
                    tmux_error: Some(e.to_string()),
                    elapsed: t.elapsed(),
                });
            }
        };
        let now = now_ms();
        let changes = if rows.iter().any(|r| r.archived_at.is_some()) {
            let active: Vec<Session> = rows
                .iter()
                .filter(|r| r.archived_at.is_none())
                .cloned()
                .collect();
            reconcile(&active, &snap, now, &self.opts)
        } else {
            reconcile(&rows, &snap, now, &self.opts)
        };
        let applied = if changes.is_empty() || !write {
            changes
        } else {
            let tw = Instant::now();
            let a = self.db.write(|tx| apply_changes_tx(tx, &changes, now))?;
            perf::record("status.write", tw.elapsed());
            a
        };
        for c in &applied {
            if let Some(row) = rows.iter_mut().find(|r| r.id == c.session_id) {
                if let Some(to) = c.to {
                    row.status = to;
                    row.status_source = StatusSource::Tmux;
                    row.status_detail = c.detail.clone();
                    row.status_updated_at = now;
                    row.status_rev += 1;
                }
                if let Some(a) = c.last_activity_at {
                    row.last_activity_at = Some(a);
                }
            }
        }
        let elapsed = t.elapsed();
        perf::record(
            if write {
                "status.pass"
            } else {
                "status.dry_pass"
            },
            elapsed,
        );
        Ok(PassReport {
            sessions: rows,
            changes: applied,
            snapshot: Some(snap),
            tmux_error: None,
            elapsed,
        })
    }
}

// ----- waking parents ([inbox] wake_parents) -------------------------------

/// Prefix of every line agent-swarm types into a session on behalf of
/// another session (wakes and `session send` between sessions).
pub fn from_prefix(sender_id: &str) -> String {
    format!("[agent-swarm from:{sender_id}]")
}

/// Longest single notice; the whole typed line is capped at [`WAKE_LINE_MAX`].
const WAKE_ITEM_MAX: usize = 300;
const WAKE_LINE_MAX: usize = 1_000;

/// One line to type into an idle parent.
#[derive(Debug, Clone, PartialEq)]
pub struct WakePlan {
    pub parent_id: String,
    pub tmux_session: String,
    /// (inbox item id, `[agent-swarm from:<child>] <notice>`), oldest first.
    pub items: Vec<(i64, String)>,
}

/// Whether a parent may be typed into now: a live Claude pane sitting at its
/// prompt (`idle`, or `waiting` because a finished turn was not looked at).
/// Never while a permission or input dialog is open, never into a shell
/// (the text would run as a command), never for archived sessions.
pub fn wakeable(parent: &Session, snap: &TmuxSnapshot) -> bool {
    parent.tool == Tool::Claude
        && parent.archived_at.is_none()
        && match parent.status {
            Status::Idle => true,
            Status::Waiting => {
                parent.status_detail.as_deref() == Some(crate::core::hook::DETAIL_TURN_COMPLETE)
            }
            _ => false,
        }
        && snap.get(&parent.tmux_session).is_some_and(|p| !p.dead)
}

/// One-line rendering of a pending item: control characters become spaces.
fn wake_text(w: &PendingWake) -> String {
    let raw = match &w.notice {
        Some(n) => n.clone(),
        None => format!("{} {}", w.kind, w.body),
    };
    let clean: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    format!(
        "{} {}",
        from_prefix(&w.from_session_id),
        truncate(clean.trim(), WAKE_ITEM_MAX)
    )
}

/// Pure planning: group pending items by recipient and keep the recipients
/// that can be woken now.
pub fn plan_wakes(
    pending: &[PendingWake],
    sessions: &[Session],
    snap: &TmuxSnapshot,
) -> Vec<WakePlan> {
    let mut plans: Vec<WakePlan> = Vec::new();
    for w in pending {
        let Some(parent) = sessions.iter().find(|s| s.id == w.session_id) else {
            continue;
        };
        if !wakeable(parent, snap) {
            continue;
        }
        let item = (w.id, wake_text(w));
        match plans.iter_mut().find(|p| p.parent_id == parent.id) {
            Some(p) => p.items.push(item),
            None => plans.push(WakePlan {
                parent_id: parent.id.clone(),
                tmux_session: parent.tmux_session.clone(),
                items: vec![item],
            }),
        }
    }
    plans
}

/// Join the notices of one wake into a single line of bounded length.
pub fn compose_wake_line(texts: &[&str]) -> String {
    let mut line = String::new();
    for (i, t) in texts.iter().enumerate() {
        let sep = if line.is_empty() { "" } else { " | " };
        if line.chars().count() + sep.len() + t.chars().count() > WAKE_LINE_MAX && !line.is_empty()
        {
            line.push_str(&format!(
                " | (+{} more: agent-swarm inbox peek)",
                texts.len() - i
            ));
            break;
        }
        line.push_str(sep);
        line.push_str(t);
    }
    line
}

/// Type pending inbox notices into idle parent panes, at most once per item
/// (each item is claimed with a compare-and-set before typing; a failed
/// send releases the claim for a later pass). Uses the pass's snapshot, so it
/// costs no extra tmux call unless something is typed. Returns the number of
/// items delivered.
pub fn wake_parents(
    db: &Db,
    tmux: &Tmux,
    report: &PassReport,
    enter_delay: Duration,
) -> Result<usize> {
    let Some(snap) = &report.snapshot else {
        return Ok(0);
    };
    let pending = db.pending_wakes()?;
    if pending.is_empty() {
        return Ok(0);
    }
    let mut delivered = 0;
    for plan in plan_wakes(&pending, &report.sessions, snap) {
        let ids: Vec<i64> = plan.items.iter().map(|(id, _)| *id).collect();
        let won = db.claim_wakes(&ids, now_ms())?;
        if won.is_empty() {
            continue;
        }
        let texts: Vec<&str> = plan
            .items
            .iter()
            .filter(|(id, _)| won.contains(id))
            .map(|(_, t)| t.as_str())
            .collect();
        let line = compose_wake_line(&texts);
        match tmux.send_text(&plan.tmux_session, &line, true, enter_delay) {
            Ok(()) => {
                delivered += won.len();
                log::info!(
                    "woke parent {} with {} inbox item(s)",
                    short_id(&plan.parent_id),
                    won.len()
                );
                db.add_event(
                    Some(&plan.parent_id),
                    "wake",
                    Some(&truncate(&line, 200)),
                    now_ms(),
                )?;
            }
            Err(e) => {
                log::warn!(
                    "waking parent {} failed (will retry): {e}",
                    short_id(&plan.parent_id)
                );
                db.unclaim_wakes(&won)?;
            }
        }
    }
    Ok(delivered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::db::tests::sample;
    use std::collections::HashMap;

    const NOW: i64 = 1_000_000_000;

    fn row(id: &str, tool: Tool, status: Status, updated: i64) -> Session {
        let mut s = sample(id, id);
        s.tool = tool;
        s.status = status;
        s.status_updated_at = updated;
        s.last_activity_at = Some(NOW - 1_000);
        s
    }

    fn pane(name: &str, dead: bool, code: Option<i32>, cmd: &str, activity_s: i64) -> PaneInfo {
        PaneInfo {
            session_name: name.into(),
            window_index: 0,
            pane_index: 0,
            pane_id: "%1".into(),
            pid: Some(1),
            dead,
            dead_status: code,
            current_command: cmd.into(),
            current_path: "/".into(),
            activity: activity_s,
            attached: 0,
            width: 80,
            height: 24,
            pane_count: 1,
        }
    }

    fn snap(panes: Vec<PaneInfo>) -> TmuxSnapshot {
        TmuxSnapshot {
            server_running: true,
            taken_at_ms: NOW,
            sessions: panes
                .into_iter()
                .map(|p| (p.session_name.clone(), p))
                .collect::<HashMap<_, _>>(),
        }
    }

    fn opts() -> ReconcileOptions {
        ReconcileOptions::default()
    }

    fn statuses(c: &[Change]) -> Vec<(String, Option<Status>)> {
        c.iter().map(|c| (c.session_id.clone(), c.to)).collect()
    }

    #[test]
    fn missing_session_marked_stopped_once() {
        let rows = vec![row("a", Tool::Claude, Status::Running, NOW - 10_000)];
        let changes = reconcile(&rows, &snap(vec![]), NOW, &opts());
        assert_eq!(
            statuses(&changes),
            vec![("a".into(), Some(Status::Stopped))]
        );
        // after applying, a second pass produces nothing
        let mut rows = rows;
        rows[0].status = Status::Stopped;
        assert!(reconcile(&rows, &snap(vec![]), NOW + 1, &opts()).is_empty());
    }

    #[test]
    fn stopped_and_error_without_tmux_stay_put() {
        let rows = vec![
            row("a", Tool::Shell, Status::Stopped, 0),
            row("b", Tool::Claude, Status::Error, 0),
        ];
        assert!(reconcile(&rows, &snap(vec![]), NOW, &opts()).is_empty());
    }

    #[test]
    fn starting_grace() {
        let rows = vec![row("a", Tool::Claude, Status::Starting, NOW - 1_000)];
        assert!(reconcile(&rows, &snap(vec![]), NOW, &opts()).is_empty());
        let rows = vec![row("a", Tool::Claude, Status::Starting, NOW - 60_000)];
        assert_eq!(
            statuses(&reconcile(&rows, &snap(vec![]), NOW, &opts())),
            vec![("a".into(), Some(Status::Stopped))]
        );
    }

    #[test]
    fn dead_pane_maps_exit_code() {
        let rows = vec![
            row("a", Tool::Claude, Status::Running, 0),
            row("b", Tool::Shell, Status::Idle, 0),
        ];
        let s = snap(vec![
            pane("as-a", true, Some(2), "claude", 0),
            pane("as-b", true, Some(0), "sh", 0),
        ]);
        let c = reconcile(&rows, &s, NOW, &opts());
        assert_eq!(
            statuses(&c),
            vec![
                ("a".into(), Some(Status::Error)),
                ("b".into(), Some(Status::Stopped))
            ]
        );
        assert_eq!(c[0].detail.as_deref(), Some("process exited with status 2"));
        // already error: no repeat
        let mut rows = rows;
        rows[0].status = Status::Error;
        rows[1].status = Status::Stopped;
        assert!(reconcile(&rows, &s, NOW, &opts()).is_empty());
    }

    #[test]
    fn shell_status_from_foreground_command() {
        let rows = vec![
            row("a", Tool::Shell, Status::Starting, NOW),
            row("b", Tool::Shell, Status::Idle, NOW),
            row("c", Tool::Shell, Status::Idle, NOW),
        ];
        let s = snap(vec![
            pane("as-a", false, None, "bash", NOW / 1000),
            pane("as-b", false, None, "cargo", NOW / 1000),
            pane("as-c", false, None, "zsh", NOW / 1000),
        ]);
        let c = reconcile(&rows, &s, NOW, &opts());
        assert_eq!(
            statuses(&c),
            vec![
                ("a".into(), Some(Status::Idle)),
                ("b".into(), Some(Status::Running))
            ]
        );
    }

    #[test]
    fn custom_tool_status_from_activity() {
        let rows = vec![
            row("a", Tool::Custom("x".into()), Status::Idle, NOW),
            row("b", Tool::Custom("x".into()), Status::Running, NOW),
        ];
        let s = snap(vec![
            pane("as-a", false, None, "x", NOW / 1000),
            pane("as-b", false, None, "x", NOW / 1000 - 60),
        ]);
        assert_eq!(
            statuses(&reconcile(&rows, &s, NOW, &opts())),
            vec![
                ("a".into(), Some(Status::Running)),
                ("b".into(), Some(Status::Idle))
            ]
        );
    }

    #[test]
    fn claude_hook_status_is_authoritative_while_alive() {
        for st in [Status::Running, Status::Waiting, Status::Idle] {
            let rows = vec![row("a", Tool::Claude, st, NOW - 1_000)];
            let s = snap(vec![pane("as-a", false, None, "claude", NOW / 1000)]);
            assert!(reconcile(&rows, &s, NOW, &opts()).is_empty(), "{st}");
        }
    }

    #[test]
    fn claude_fallbacks() {
        let o = opts();
        // no hook after start → waiting
        let rows = vec![row(
            "a",
            Tool::Claude,
            Status::Starting,
            NOW - o.claude_ready_timeout_ms,
        )];
        let s = snap(vec![pane("as-a", false, None, "claude", NOW / 1000)]);
        assert_eq!(
            statuses(&reconcile(&rows, &s, NOW, &o)),
            vec![("a".into(), Some(Status::Waiting))]
        );
        // running but silent for long → idle
        let rows = vec![row("a", Tool::Claude, Status::Running, NOW - 120_000)];
        let s = snap(vec![pane(
            "as-a",
            false,
            None,
            "claude",
            (NOW - 120_000) / 1000,
        )]);
        assert_eq!(
            statuses(&reconcile(&rows, &s, NOW, &o)),
            vec![("a".into(), Some(Status::Idle))]
        );
        // running, old hook, but output is flowing → unchanged
        let s = snap(vec![pane("as-a", false, None, "claude", NOW / 1000)]);
        let c = reconcile(&rows, &s, NOW, &o);
        assert!(c.iter().all(|c| c.to.is_none()), "{c:?}");
    }

    #[test]
    fn hook_error_kept_while_alive_but_tmux_error_adopted() {
        let mut r = row("a", Tool::Claude, Status::Error, NOW - 60_000);
        r.status_source = StatusSource::Hook;
        let s = snap(vec![pane("as-a", false, None, "claude", NOW / 1000 - 100)]);
        assert!(
            reconcile(&[r.clone()], &s, NOW, &opts())
                .iter()
                .all(|c| c.to.is_none())
        );
        r.status_source = StatusSource::Tmux;
        assert_eq!(
            statuses(&reconcile(&[r], &s, NOW, &opts())),
            vec![("a".into(), Some(Status::Idle))]
        );
    }

    #[test]
    fn stopped_but_alive_is_adopted_after_grace() {
        let s = snap(vec![pane("as-a", false, None, "bash", NOW / 1000)]);
        let fresh = vec![row("a", Tool::Shell, Status::Stopped, NOW - 100)];
        assert!(reconcile(&fresh, &s, NOW, &opts()).is_empty());
        let old = vec![row("a", Tool::Shell, Status::Stopped, NOW - 60_000)];
        let c = reconcile(&old, &s, NOW, &opts());
        assert_eq!(statuses(&c), vec![("a".into(), Some(Status::Idle))]);
        assert_eq!(c[0].detail.as_deref(), Some("adopted live tmux session"));
    }

    #[test]
    fn activity_only_written_when_advanced_enough() {
        let mut r = row("a", Tool::Claude, Status::Idle, NOW);
        r.last_activity_at = Some(NOW - 5_000);
        let s = snap(vec![pane("as-a", false, None, "claude", NOW / 1000)]);
        assert!(reconcile(&[r.clone()], &s, NOW, &opts()).is_empty());
        r.last_activity_at = Some(NOW - 60_000);
        let c = reconcile(&[r], &s, NOW, &opts());
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].to, None);
        assert_eq!(c[0].last_activity_at, Some(NOW));
    }

    fn claude_parent(id: &str, status: Status, detail: Option<&str>) -> Session {
        let mut s = row(id, Tool::Claude, status, NOW);
        s.status_detail = detail.map(str::to_string);
        s
    }

    fn pending(id: i64, to: &str, from: &str, notice: Option<&str>) -> PendingWake {
        PendingWake {
            id,
            session_id: to.into(),
            from_session_id: from.into(),
            kind: "done".into(),
            body: "child body\nsecond line".into(),
            notice: notice.map(str::to_string),
            created_at: 1,
        }
    }

    #[test]
    fn wake_eligibility() {
        let s = snap(vec![
            pane("as-idle", false, None, "claude", 0),
            pane("as-turn", false, None, "claude", 0),
            pane("as-perm", false, None, "claude", 0),
            pane("as-busy", false, None, "claude", 0),
            pane("as-dead", true, Some(1), "claude", 0),
            pane("as-shell", false, None, "bash", 0),
            pane("as-arch", false, None, "claude", 0),
        ]);
        let mut arch = claude_parent("arch", Status::Idle, None);
        arch.archived_at = Some(1);
        let mut shell = row("shell", Tool::Shell, Status::Idle, NOW);
        shell.status_detail = None;
        let sessions = vec![
            claude_parent("idle", Status::Idle, Some("startup")),
            claude_parent(
                "turn",
                Status::Waiting,
                Some(crate::core::hook::DETAIL_TURN_COMPLETE),
            ),
            claude_parent("perm", Status::Waiting, Some("permission_prompt: Bash")),
            claude_parent("busy", Status::Running, None),
            claude_parent("dead", Status::Idle, None),
            claude_parent("gone", Status::Idle, None),
            shell,
            arch,
        ];
        let items: Vec<PendingWake> = sessions
            .iter()
            .enumerate()
            .map(|(i, s)| pending(i as i64 + 1, &s.id, "kid", Some("done status=ok summary=x")))
            .collect();
        let plans = plan_wakes(&items, &sessions, &s);
        let woken: Vec<&str> = plans.iter().map(|p| p.parent_id.as_str()).collect();
        assert_eq!(woken, vec!["idle", "turn"]);
        assert_eq!(
            plans[0].items[0].1,
            "[agent-swarm from:kid] done status=ok summary=x"
        );
    }

    #[test]
    fn wake_lines_are_single_bounded_lines() {
        let sessions = vec![claude_parent("p", Status::Idle, None)];
        let s = snap(vec![pane("as-p", false, None, "claude", 0)]);
        let items = vec![
            pending(1, "p", "c1", None),
            pending(2, "p", "c2", Some("urgent NEED: x")),
        ];
        let plans = plan_wakes(&items, &sessions, &s);
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].items.len(), 2);
        // no stored notice: kind + body, newlines flattened
        assert_eq!(
            plans[0].items[0].1,
            "[agent-swarm from:c1] done child body second line"
        );
        let texts: Vec<&str> = plans[0].items.iter().map(|(_, t)| t.as_str()).collect();
        let line = compose_wake_line(&texts);
        assert!(!line.contains('\n'));
        assert!(
            line.contains(" | [agent-swarm from:c2] urgent NEED: x"),
            "{line}"
        );
        let long = "y".repeat(400);
        let many: Vec<&str> = (0..10).map(|_| long.as_str()).collect();
        let line = compose_wake_line(&many);
        assert!(line.chars().count() < WAKE_LINE_MAX + 60, "{}", line.len());
        assert!(line.ends_with("more: agent-swarm inbox peek)"), "{line}");
    }

    #[test]
    fn pass_skips_archived_and_dry_pass_writes_nothing() {
        let db = Db::open_in_memory().unwrap();
        let mut live = sample("l", "live");
        live.status = Status::Running;
        db.insert_session(&live).unwrap();
        let mut arch = sample("a", "archived");
        arch.status = Status::Running;
        arch.archived_at = Some(5);
        db.insert_session(&arch).unwrap();
        // a socket with no server: an empty snapshot
        let tmux = Tmux::new(
            "tmux",
            &format!("agent-swarm-unit-none-{}", std::process::id()),
            Duration::from_secs(5),
        );
        let engine = StatusEngine::new(&db, &tmux, ReconcileOptions::default());
        let dry = engine.dry_pass().unwrap();
        assert_eq!(
            statuses(&dry.changes),
            vec![("l".into(), Some(Status::Stopped))]
        );
        assert_eq!(
            db.get_session("l").unwrap().unwrap().status,
            Status::Running
        );
        assert_eq!(db.count_events("l", "status:stopped").unwrap(), 0);
        let real = engine.pass().unwrap();
        assert_eq!(
            statuses(&real.changes),
            vec![("l".into(), Some(Status::Stopped))]
        );
        assert_eq!(
            db.get_session("l").unwrap().unwrap().status,
            Status::Stopped
        );
        assert_eq!(
            db.get_session("a").unwrap().unwrap().status,
            Status::Running
        );
        assert_eq!(real.sessions.len(), 2, "archived rows are still reported");
    }

    #[test]
    fn apply_is_compare_and_set_and_notifies_parent() {
        let db = Db::open_in_memory().unwrap();
        let mut parent = sample("p", "parent");
        parent.status = Status::Idle;
        db.insert_session(&parent).unwrap();
        let mut child = sample("c", "child");
        child.status = Status::Running;
        child.parent_id = Some("p".into());
        db.insert_session(&child).unwrap();

        let rows = db.list_sessions(true).unwrap();
        let changes = reconcile(&rows, &snap(vec![]), NOW, &opts());
        assert_eq!(changes.len(), 2);
        // a concurrent writer bumps the parent's rev first
        db.set_status("p", Status::Running, StatusSource::Hook, None, NOW)
            .unwrap();
        let applied = db.write(|tx| apply_changes_tx(tx, &changes, NOW)).unwrap();
        assert_eq!(
            statuses(&applied),
            vec![("c".into(), Some(Status::Stopped))]
        );
        assert_eq!(
            db.get_session("p").unwrap().unwrap().status,
            Status::Running
        );
        let inbox = db.peek_inbox("p").unwrap();
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox[0].kind, "stopped");
        assert_eq!(inbox[0].from_session_id.as_deref(), Some("c"));
        assert_eq!(
            db.pending_wakes().unwrap()[0].notice.as_deref(),
            Some("stopped tmux session gone")
        );
    }
}
