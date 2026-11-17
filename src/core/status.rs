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
//! * The end of every launch is recorded exactly once, as a death record
//!   ([`crate::core::death`]) written in the same compare-and-set as the
//!   status change:
//!   * pane dead (`remain-on-exit on` keeps every exited pane): exit status
//!     0 → `stopped`, otherwise `error`; the last lines are captured and the
//!     dead pane is then reaped (killed by pane id);
//!   * tmux session missing → `stopped`, classified as session killed,
//!     server exited or host rebooted. Never respawned.
//! * pane alive:
//!   * shell: foreground command is a shell → `idle`, else `running`;
//!   * custom tool: window activity within the last few seconds → `running`,
//!     else `idle`;
//!   * claude: hooks are authoritative. Two fallbacks: still `starting` with
//!     no hook after a timeout → `waiting` (e.g. the workspace-trust dialog
//!     holds hooks back), and `running` with no pane output for a while →
//!     `idle` (an interrupted turn fires no Stop hook). A turn that ended
//!     with background work in flight (`running`, detail `background: ...`)
//!     is quiet by design: it becomes `waiting` (turn-complete) only once
//!     the pane's footer no longer shows background work (the work was
//!     stopped from Claude's task list, which fires no hook).
//!   * a `stopped` row whose tmux session is alive (e.g. a crash between
//!     creating the tmux session and updating the DB) is adopted after a
//!     grace period.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use rusqlite::{Transaction, params};

use crate::core::db::{self, Db, NewDeath, PendingWake};
use crate::core::death::{self, DeathRecord, LaunchFacts, PaneEnd, Verdict};
use crate::core::error::Result;
use crate::core::hook;
use crate::core::model::{Group, Session, Status, StatusSource, Tool};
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

/// How far a timestamp may lie in the future (another process's clock
/// read, rounding) before it is taken as written by a clock that was since
/// stepped back: such a time is outside every grace and activity window
/// (waiting for the clock to catch up could take hours).
pub const CLOCK_SLACK_MS: i64 = 1_000;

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
    /// The launch ended: record it (and reap the dead pane, if any).
    pub death: Option<PendingDeath>,
    /// A live tmux session was adopted: reopen the launch.
    pub reopen: bool,
    /// The pane (`%N`) of a quiet Claude whose turn ended with background
    /// work in flight: the pass applies this change only when that pane's
    /// footer no longer shows background work (see
    /// [`claude_footer_shows_background`]).
    pub background_check: Option<String>,
}

/// A launch end found by [`reconcile`], to be recorded by the pass.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingDeath {
    pub launch_gen: i64,
    pub verdict: Verdict,
    pub started_at: Option<i64>,
    /// The dead pane (`%N`) to capture and then reap; `None` when the tmux
    /// session is gone.
    pub pane_id: Option<String>,
    pub unit: Option<String>,
    pub server_unit: Option<String>,
    /// Last lines of the dead pane (filled in by the pass before writing).
    pub tail: Option<String>,
}

/// Build the death for a row whose launch ended as `end`.
fn pending_death(row: &Session, end: &PaneEnd, pane_id: Option<&str>, now: i64) -> PendingDeath {
    let facts = LaunchFacts {
        started_at: row.started_at,
        boot_id: row.launch_boot_id.as_deref(),
        server_start_s: row.launch_server_start,
    };
    let verdict = death::classify(end, &facts, crate::core::util::boot_id(), now);
    // A shell's own exit was asked for by its user, whatever the status.
    let verdict = if row.tool == Tool::Shell {
        verdict.ended_by_user()
    } else {
        verdict
    };
    PendingDeath {
        launch_gen: row.launch_gen,
        verdict,
        started_at: row.started_at,
        pane_id: pane_id.map(str::to_string),
        unit: row.launch_unit.clone(),
        server_unit: row.launch_server_unit.clone(),
        tail: None,
    }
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
            // Activity "in the future" (the clock was stepped back since)
            // is not fresh output.
            let since = now - pane.activity * 1000;
            if (-CLOCK_SLACK_MS..=opts.activity_window_ms).contains(&since) {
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
    // The launch's end has not been recorded yet. A live status without an
    // open launch (rows from before death records) counts too.
    let is_open = |row: &Session| row.launch_open() || row.status.is_live();
    // A start writes `starting` before it creates the tmux session: a
    // missing session is not an end yet, for a while. Not once the start
    // recorded the pane tmux created (the session existed and is gone), and
    // not for a status written "in the future" (the clock was stepped back
    // since: waiting for it to catch up could take hours).
    let starting_grace = |row: &Session| {
        row.status == Status::Starting
            && row.launch_pane_id.is_none()
            && (-CLOCK_SLACK_MS..opts.starting_grace_ms).contains(&(now - row.status_updated_at))
    };
    // Open launches whose tmux session vanished, per server they ran on:
    // several at once means the server went away under them. (A start
    // still in its grace has not vanished.)
    let mut vanished: HashMap<Option<i64>, usize> = HashMap::new();
    for row in rows {
        if is_open(row) && snap.get(&row.tmux_session).is_none() && !starting_grace(row) {
            *vanished.entry(row.launch_server_start).or_insert(0) += 1;
        }
    }
    for row in rows {
        let pane = snap.get(&row.tmux_session);
        let age = now - row.status_updated_at;
        let open = is_open(row);
        let mut death: Option<PendingDeath> = None;
        let mut reopen = false;
        let mut background_check: Option<String> = None;
        let target: Option<(Status, Option<String>)> = match pane {
            None => match row.status {
                _ if starting_grace(row) => None,
                _ if open => {
                    let end = PaneEnd::Missing {
                        server_running: snap.server_running,
                        server_start_s: snap.server_start,
                        with_others: vanished
                            .get(&row.launch_server_start)
                            .is_some_and(|n| *n > 1),
                    };
                    let d = pending_death(row, &end, None, now);
                    let t = (d.verdict.status, Some(d.verdict.detail.clone()));
                    death = Some(d);
                    Some(t)
                }
                _ => None,
            },
            Some(p) if p.dead => {
                let end = PaneEnd::Exited {
                    status: p.dead_status,
                    signal: p.dead_signal,
                    dead_time_s: p.dead_time,
                };
                let d = pending_death(row, &end, Some(&p.pane_id), now);
                let t = (d.verdict.status, Some(d.verdict.detail.clone()));
                if open {
                    death = Some(d);
                    Some(t)
                } else {
                    // Already recorded (the reap failed or raced): only fix
                    // the status if it disagrees.
                    (row.status != t.0).then_some(t)
                }
            }
            Some(p) => match row.status {
                // Claude reported its end (SessionEnd) and its process is
                // still exiting (MCP servers shutting down, a wrapper
                // script): the pane's death will close the launch. Adopting
                // it back first would show stopped -> idle -> stopped.
                Status::Stopped if row.status_source == StatusSource::Hook && row.launch_open() => {
                    None
                }
                Status::Stopped => (age >= opts.adopt_grace_ms).then(|| {
                    reopen = true;
                    (
                        derived_live_status(&row.tool, p, now, opts),
                        Some("adopted live tmux session".into()),
                    )
                }),
                Status::Error if row.status_source == StatusSource::Tmux => {
                    (age >= opts.adopt_grace_ms).then(|| {
                        reopen = true;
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
                            if row.status_source == StatusSource::Hook
                                && hook::is_background_detail(row.status_detail.as_deref())
                            {
                                // The turn ended with background work in
                                // flight; a background shell prints nothing
                                // to the pane. Claude ends this state with a
                                // new turn, except when the work is stopped
                                // from its task list (no hook fires): then
                                // the turn is complete, as Stop would have
                                // said, once the footer no longer shows it.
                                background_check = Some(p.pane_id.clone());
                                Some((Status::Waiting, Some(hook::DETAIL_TURN_COMPLETE.into())))
                            } else {
                                Some((
                                    Status::Idle,
                                    Some("no output for a while (interrupted?)".into()),
                                ))
                            }
                        } else {
                            None
                        }
                    }
                },
            },
        };

        // (activity "in the future", from before the clock was stepped
        // back, is not stored: later activity could not replace it)
        let pane_activity_ms = pane
            .filter(|p| !p.dead && p.activity > 0)
            .map(|p| p.activity * 1000)
            .filter(|a| *a <= now + CLOCK_SLACK_MS);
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
                death,
                reopen,
                background_check,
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
                            death: None,
                            reopen: false,
                            background_check: None,
                        });
                    }
                }
            }
        }
    }
    out
}

/// Pane units to remember: rows whose open launch has a live pane but no
/// recorded unit yet, once the pane had time to move into its own scope
/// (tmux does that asynchronously). Reads `/proc`, only for those rows (so
/// normally for none). Returns (session id, launch gen, unit).
pub fn units_to_record(
    rows: &[Session],
    snap: &TmuxSnapshot,
    now: i64,
) -> Vec<(String, i64, String)> {
    let mut out = Vec::new();
    for row in rows {
        if row.launch_unit.is_some()
            || !row.launch_open()
            || row.archived_at.is_some()
            || row.started_at.is_some_and(|s| now - s < UNIT_SETTLE_MS)
        {
            continue;
        }
        let Some(pid) = snap
            .get(&row.tmux_session)
            .filter(|p| !p.dead)
            .and_then(|p| p.pid)
        else {
            continue;
        };
        // "" = checked, but unknown (no cgroup v2): never read again for
        // this launch. A unit equal to the server's means the pane never
        // got a scope of its own (doctor reports that).
        let unit = crate::core::systemd::unit_of_pid(pid).unwrap_or_default();
        out.push((row.id.clone(), row.launch_gen, unit));
    }
    out
}

/// How long after a start the pane's unit is looked up.
const UNIT_SETTLE_MS: i64 = 2_000;

/// Apply changes with compare-and-set; returns the changes that applied.
/// A change with a death records it (status, closed launch, death row) in
/// the same compare-and-set.
pub fn apply_changes_tx(tx: &Transaction<'_>, changes: &[Change], now: i64) -> Result<Vec<Change>> {
    let mut applied = Vec::with_capacity(changes.len());
    for c in changes {
        let n = match (&c.death, c.to) {
            (Some(d), _) => {
                let won = db::record_death_tx(
                    tx,
                    &NewDeath {
                        session_id: &c.session_id,
                        launch_gen: d.launch_gen,
                        verdict: &d.verdict,
                        started_at: d.started_at,
                        detected_at: now,
                        tail: d.tail.as_deref(),
                        unit: d.unit.as_deref(),
                        server_unit: d.server_unit.as_deref(),
                        set_status: true,
                    },
                    Some(c.expected_rev),
                )?;
                if won && c.last_activity_at.is_some() {
                    tx.prepare_cached("UPDATE sessions SET last_activity_at = ?2 WHERE id = ?1")?
                        .execute(params![c.session_id, c.last_activity_at])?;
                }
                usize::from(won)
            }
            (None, Some(to)) => tx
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
            (None, None) => tx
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
        if c.reopen {
            tx.prepare_cached(
                "UPDATE sessions SET ended_gen = MIN(ended_gen, launch_gen - 1) WHERE id = ?1",
            )?
            .execute([&c.session_id])?;
        }
        if let Some(to) = c.to {
            if c.death.is_none() {
                // (record_death_tx logged the status event already)
                db::insert_event_tx(
                    tx,
                    Some(&c.session_id),
                    &format!("status:{to}"),
                    c.detail.as_deref(),
                    now,
                )?;
            }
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
                // A recorded death always reaches the parent (also when a
                // hook had already set the status, e.g. SessionEnd).
                if matches!(to, Status::Stopped | Status::Error)
                    && (c.from != to || c.death.is_some())
                {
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
#[derive(Debug, Clone, Default)]
pub struct PassReport {
    /// All sessions (including archived) with the applied changes folded in.
    pub sessions: Vec<Session>,
    /// Changes that were actually written.
    pub changes: Vec<Change>,
    /// The tmux snapshot (None when tmux failed; then no changes are made).
    pub snapshot: Option<TmuxSnapshot>,
    /// Set when the tmux call failed (timeout, missing binary, ...), or when
    /// its answer cannot be trusted (sessions missing from it whose panes are
    /// alive under a tmux server this process cannot reach). Front ends must
    /// not start or recover anything then.
    pub tmux_error: Option<String>,
    /// Dead panes this pass reaped (the server exits when that killed its
    /// last session).
    pub reaped: usize,
    pub elapsed: Duration,
    /// Groups, when asked for ([`PassExtras::groups`]).
    pub groups: Option<Vec<Group>>,
    /// The newest death record of each session (without tails), when asked
    /// for ([`PassExtras::last_deaths`]).
    pub last_deaths: Option<HashMap<String, DeathRecord>>,
}

impl PassReport {
    /// Deaths this pass recorded.
    pub fn deaths(&self) -> impl Iterator<Item = (&Change, &PendingDeath)> {
        self.changes
            .iter()
            .filter_map(|c| c.death.as_ref().map(|d| (c, d)))
    }
}

/// Extra reads a front end wants with a pass (the TUI asks for both).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PassExtras {
    pub groups: bool,
    pub last_deaths: bool,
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
    ///
    /// One tmux call (`list-panes -a`) in the steady state. When launches
    /// ended with a dead pane, two more: one capturing the dead panes' last
    /// lines, one reaping them after their deaths were recorded. While a
    /// Claude waits quietly on background work, one more capturing the
    /// footer of those panes (see [`Change::background_check`]).
    pub fn pass(&self) -> Result<PassReport> {
        self.run(true, PassExtras::default())
    }

    /// [`StatusEngine::pass`] plus extra reads (groups, last deaths).
    pub fn pass_with(&self, extras: PassExtras) -> Result<PassReport> {
        self.run(true, extras)
    }

    /// A pass that writes nothing: `changes` are the changes a real pass
    /// would try to apply (folded into `sessions`), no inbox items are
    /// posted, no dead pane is captured or reaped (the footer of a Claude
    /// waiting on background work is read, as a pass would). Used by
    /// `doctor`.
    pub fn dry_pass(&self) -> Result<PassReport> {
        self.run(false, PassExtras::default())
    }

    fn run(&self, write: bool, extras: PassExtras) -> Result<PassReport> {
        let t = Instant::now();
        // A long-running front end (the TUI) must not keep writing with the
        // semantics of a schema another agent-swarm has since migrated away.
        let v = self.db.schema_version()?;
        if v != self.db.schema() {
            return Err(crate::core::error::Error::Invalid(format!(
                "the database {} is now at schema v{v}, but this agent-swarm opened it at v{}: \
                 another (newer) agent-swarm migrated it; restart this one",
                self.db.path().display(),
                self.db.schema()
            )));
        }
        let mut rows = self.db.list_sessions(true)?;
        let read_extras = |r: &mut PassReport| -> Result<()> {
            if extras.groups {
                r.groups = Some(self.db.list_groups()?);
            }
            if extras.last_deaths {
                r.last_deaths = Some(self.db.last_deaths()?);
            }
            Ok(())
        };
        let snap = match self.tmux.list_panes() {
            Ok(s) => s,
            Err(e) => {
                log::warn!("status pass: tmux unavailable, keeping stored statuses: {e}");
                let mut r = PassReport {
                    sessions: rows,
                    tmux_error: Some(e.to_string()),
                    elapsed: t.elapsed(),
                    ..PassReport::default()
                };
                read_extras(&mut r)?;
                return Ok(r);
            }
        };
        let now = now_ms();
        let mut changes = if rows.iter().any(|r| r.archived_at.is_some()) {
            let active: Vec<Session> = rows
                .iter()
                .filter(|r| r.archived_at.is_none())
                .cloned()
                .collect();
            reconcile(&active, &snap, now, &self.opts)
        } else {
            reconcile(&rows, &snap, now, &self.opts)
        };
        let hidden = hidden_sessions(&rows, &changes, &snap);
        let unreliable = (!hidden.is_empty()).then(|| {
            changes.retain(|c| !hidden.iter().any(|h| h.0 == c.session_id));
            let list: Vec<String> = hidden
                .iter()
                .map(|(_, title, pid, server)| format!("{title} (pid {pid}, tmux pid {server})"))
                .collect();
            let msg = format!(
                "{} session(s) missing from tmux socket '{}' have panes still alive under a \
                 tmux server this process cannot reach ({}); is TMUX_TMPDIR different, or are \
                 permissions wrong? Nothing was recorded",
                hidden.len(),
                self.tmux.socket_name(),
                list.join(", ")
            );
            log::warn!("status pass: {msg}");
            msg
        });
        // (read-only, so a dry pass reports what a pass would really do)
        self.check_background(&mut changes);
        let units = if write {
            units_to_record(&rows, &snap, now)
        } else {
            Vec::new()
        };
        let applied = if !write || (changes.is_empty() && units.is_empty()) {
            changes
        } else {
            self.capture_dead_tails(&mut changes);
            let tw = Instant::now();
            let a = self.db.write(|tx| {
                for (id, launch_gen, unit) in &units {
                    db::set_launch_unit_tx(tx, id, *launch_gen, unit)?;
                }
                apply_changes_tx(tx, &changes, now)
            })?;
            perf::record("status.write", tw.elapsed());
            for (id, launch_gen, unit) in &units {
                if let Some(row) = rows
                    .iter_mut()
                    .find(|r| &r.id == id && r.launch_gen == *launch_gen)
                {
                    row.launch_unit = Some(unit.clone());
                }
            }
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
                if let Some(d) = &c.death {
                    row.ended_gen = row.launch_gen;
                    if !d.verdict.keeps_desired_running() {
                        row.desired_running = false;
                    }
                }
                if c.reopen {
                    row.ended_gen = row.ended_gen.min(row.launch_gen - 1);
                }
            }
        }
        // Dead panes whose launch end is recorded (now, or by an earlier pass
        // whose reap failed) are reaped: one guarded call (dead panes of the
        // same session only).
        let reaped = if write {
            self.reap_dead_panes(&rows, &snap)
        } else {
            0
        };
        let elapsed = t.elapsed();
        perf::record(
            if write {
                "status.pass"
            } else {
                "status.dry_pass"
            },
            elapsed,
        );
        let mut report = PassReport {
            sessions: rows,
            changes: applied,
            snapshot: Some(snap),
            tmux_error: unreliable,
            reaped,
            elapsed,
            ..PassReport::default()
        };
        read_extras(&mut report)?;
        Ok(report)
    }

    /// Settle the changes that wait for a background check (see
    /// [`Change::background_check`]): one tmux call captures those panes. A
    /// pane that still shows background work, or that could not be
    /// captured, keeps its row as it is (only a newer activity time is
    /// written).
    fn check_background(&self, changes: &mut Vec<Change>) {
        let ids: Vec<String> = changes
            .iter()
            .filter_map(|c| c.background_check.clone())
            .collect();
        if ids.is_empty() {
            return;
        }
        let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        let screens = self.tmux.capture_panes(&refs, 1).unwrap_or_else(|e| {
            log::warn!("capturing panes with background work failed: {e}");
            HashMap::new()
        });
        changes.retain_mut(|c| {
            let Some(pane) = &c.background_check else {
                return true;
            };
            if screens
                .get(pane)
                .is_some_and(|s| !claude_footer_shows_background(s))
            {
                return true;
            }
            c.to = None;
            c.detail = None;
            c.background_check = None;
            c.last_activity_at.is_some()
        });
    }

    /// Capture the last lines of every dead pane whose death is about to be
    /// recorded (one tmux call for all of them).
    fn capture_dead_tails(&self, changes: &mut [Change]) {
        let ids: Vec<String> = changes
            .iter()
            .filter_map(|c| c.death.as_ref()?.pane_id.clone())
            .collect();
        if ids.is_empty() {
            return;
        }
        let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        match self.tmux.capture_panes(&refs, death::TAIL_LINES + 5) {
            Ok(mut tails) => {
                for c in changes.iter_mut() {
                    if let Some(d) = c.death.as_mut() {
                        if let Some(text) = d.pane_id.as_ref().and_then(|p| tails.remove(p)) {
                            d.tail = Some(death::clean_tail(&text, death::TAIL_LINES));
                        }
                    }
                }
            }
            Err(e) => log::warn!("capturing dead panes failed: {e}"),
        }
    }

    /// Kill the dead panes of sessions whose launch end is recorded (`rows`
    /// as updated by this pass). By pane id, and only while that pane is
    /// still dead and in the same session, so a session restarted meanwhile
    /// (or a pane id reused by a new server) is never hit. Returns how many
    /// panes it tried to reap.
    fn reap_dead_panes(&self, rows: &[Session], snap: &TmuxSnapshot) -> usize {
        let panes: Vec<(&str, Option<&str>)> = rows
            .iter()
            .filter(|r| r.archived_at.is_none() && !r.launch_open() && !r.status.is_live())
            .filter_map(|r| {
                let p = snap.get(&r.tmux_session).filter(|p| p.dead)?;
                Some((p.pane_id.as_str(), Some(r.tmux_session.as_str())))
            })
            .collect();
        if panes.is_empty() {
            return 0;
        }
        if let Err(e) = self.tmux.kill_dead_panes(&panes) {
            log::warn!("reaping dead panes failed: {e}");
        }
        panes.len()
    }
}

/// Sessions a pass would record as vanished although their launch's pane
/// process is alive under a tmux server other than the one this pass sees
/// (the server is there, this process just cannot reach it): (id, title,
/// pane pid, server pid). Reads `/proc`, only for vanished sessions.
fn hidden_sessions(
    rows: &[Session],
    changes: &[Change],
    snap: &TmuxSnapshot,
) -> Vec<(String, String, u32, u32)> {
    let check = |row: &Session| -> Option<(String, String, u32, u32)> {
        let pid = u32::try_from(row.launch_pane_pid?).ok()?;
        let server = crate::core::procscan::alive_under_tmux(pid, row.launch_pane_start)?;
        (snap.server_pid != Some(server)).then(|| (row.id.clone(), row.title.clone(), pid, server))
    };
    let candidates: Vec<&Session> = changes
        .iter()
        .filter(|c| c.death.as_ref().is_some_and(|d| d.pane_id.is_none()))
        .filter_map(|c| rows.iter().find(|r| r.id == c.session_id))
        .filter(|r| check(r).is_some())
        .collect();
    if candidates.is_empty() {
        return Vec::new();
    }
    // Right after a server was killed its panes can outlive it for a few
    // milliseconds: only panes still alive a moment later are hidden.
    std::thread::sleep(HIDDEN_RECHECK);
    candidates.into_iter().filter_map(check).collect()
}

/// Pause before a vanished session's live pane is believed (see
/// [`hidden_sessions`]).
const HIDDEN_RECHECK: Duration = Duration::from_millis(250);

/// Whether a Claude pane's screen shows background work: below its prompt
/// box (after the last rule line), Claude's footer counts it, as in
/// `⏵⏵ auto mode on · 1 shell · ↓ to manage` (Claude Code 2.1.x). Only the
/// kinds a background detail counts (shells, agents, workflows, teammates)
/// are looked for; a screen without a rule line shows none.
pub fn claude_footer_shows_background(screen: &str) -> bool {
    let lines: Vec<&str> = screen.lines().collect();
    let Some(rule) = lines.iter().rposition(|l| is_rule_line(l)) else {
        return false;
    };
    lines[rule + 1..].iter().any(|l| counts_background_work(l))
}

/// A box-drawing line, such as the rules around Claude's prompt.
fn is_rule_line(line: &str) -> bool {
    let t = line.trim();
    t.chars().count() >= 10 && t.chars().all(|c| ('\u{2500}'..='\u{257f}').contains(&c))
}

/// `<n> shell(s)`, `<n> agent(s)`, ... with at most one word between the
/// count and the kind (`1 background agent`).
fn counts_background_work(line: &str) -> bool {
    let is_kind = |w: &str| {
        let w = w.to_ascii_lowercase();
        let w = w.strip_suffix('s').unwrap_or(&w);
        matches!(w, "shell" | "agent" | "subagent" | "workflow" | "teammate")
    };
    let words: Vec<&str> = line
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    words.iter().enumerate().any(|(i, w)| {
        w.parse::<u32>().is_ok_and(|n| n > 0) && words[i + 1..].iter().take(2).any(|k| is_kind(k))
    })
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
    /// The parent launch's pane (`%N`), where the line is typed.
    pub pane_id: Option<String>,
    /// (inbox item id, `[agent-swarm from:<child>] <notice>`), oldest first.
    pub items: Vec<(i64, String)>,
}

/// Whether a parent may be typed into now: a live Claude pane sitting at its
/// prompt (`idle`, `waiting` because a finished turn was not looked at, or
/// `running` with only background work in flight after its turn ended),
/// as reported by Claude's hooks or the user (never a status the status pass
/// guessed: "no output for a while", an adopted session). Never while a
/// permission or input dialog is open, never into a shell (the text would
/// run as a command: neither a shell session nor a pane whose foreground
/// program is a shell), never for archived sessions.
pub fn wakeable(parent: &Session, snap: &TmuxSnapshot) -> bool {
    parent.tool == Tool::Claude
        && parent.archived_at.is_none()
        && matches!(
            parent.status_source,
            StatusSource::Hook | StatusSource::User
        )
        && match parent.status {
            Status::Idle => true,
            Status::Waiting => {
                parent.status_detail.as_deref() == Some(crate::core::hook::DETAIL_TURN_COMPLETE)
            }
            // its turn ended; only background work is in flight
            Status::Running => hook::is_background_detail(parent.status_detail.as_deref()),
            _ => false,
        }
        && snap
            .get(&parent.tmux_session)
            .is_some_and(|p| !p.dead && !is_shell_command(&p.current_command))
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
                pane_id: parent.launch_pane_id.clone(),
                items: vec![item],
            }),
        }
    }
    plans
}

/// `meta` key: when `[inbox] wake_parents` was turned (back) on, ms.
pub const META_WAKE_SINCE: &str = "wake_parents_since";

/// `meta` key: a status pass ran with `[inbox] wake_parents` off (ms).
pub const META_WAKES_OFF: &str = "wake_parents_off";

/// Inbox items posted before this (ms) are never typed. When waking is
/// turned (back) on after passes ran with it off, that is now: turning
/// `[inbox] wake_parents` on never types a backlog of old items into
/// parents. Without such a pass (it was always on), every pending item
/// counts.
fn wake_epoch(db: &Db) -> Result<i64> {
    if db.get_meta(META_WAKES_OFF)?.is_none() {
        return Ok(db
            .get_meta(META_WAKE_SINCE)?
            .and_then(|v| v.parse().ok())
            .unwrap_or(i64::MIN));
    }
    let now = now_ms();
    db.write(|tx| {
        tx.execute("DELETE FROM meta WHERE key = ?1", [META_WAKES_OFF])?;
        tx.execute(
            "INSERT INTO meta(key, value) VALUES (?1, ?2) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![META_WAKE_SINCE, now.to_string()],
        )?;
        Ok(())
    })?;
    log::info!("[inbox] wake_parents was turned on: older inbox items are not typed");
    Ok(now)
}

/// A pass with `[inbox] wake_parents` off: remember that, so turning it on
/// later starts a new epoch ([`wake_epoch`]). One read; a write only on the
/// first such pass.
pub fn wakes_disabled(db: &Db) -> Result<()> {
    if db.get_meta(META_WAKES_OFF)?.is_none() {
        db.meta_or_insert(META_WAKES_OFF, &now_ms().to_string())?;
    }
    Ok(())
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
    if report.tmux_error.is_some() {
        return Ok(0);
    }
    let pending = db.pending_wakes_since(wake_epoch(db)?)?;
    if pending.is_empty() {
        return Ok(0);
    }
    let mut delivered = 0;
    for plan in plan_wakes(&pending, &report.sessions, snap) {
        // Type into the parent launch's own pane, and only while Claude (not
        // a shell) is its foreground program.
        let target = match tmux.typing_target(&plan.tmux_session, plan.pane_id.as_deref()) {
            Ok(crate::core::tmux::TypingTarget::Pane { id, command })
                if !is_shell_command(&command) =>
            {
                id
            }
            Ok(t) => {
                log::debug!(
                    "not waking parent {}: its pane is not a Claude prompt ({t:?})",
                    short_id(&plan.parent_id)
                );
                continue;
            }
            Err(e) => {
                log::warn!("not waking parent {}: {e}", short_id(&plan.parent_id));
                continue;
            }
        };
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
        match tmux.send_text_to(&target, &plan.tmux_session, &line, true, enter_delay) {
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
            dead_signal: None,
            dead_time: None,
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
            server_start: None,
            server_pid: None,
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

    /// A turn that ended with background work in flight is quiet by design:
    /// silence alone never makes it idle. It becomes a finished turn only
    /// once its pane's footer is checked (by the pass) and shows no
    /// background work.
    #[test]
    fn a_quiet_turn_with_background_work_waits_for_a_footer_check() {
        let o = opts();
        let quiet = |age: i64| {
            snap(vec![pane(
                "as-a",
                false,
                None,
                "claude",
                (NOW - age) / 1000,
            )])
        };
        let mut r = row("a", Tool::Claude, Status::Running, NOW - 120_000);
        r.status_source = StatusSource::Hook;
        r.status_detail = Some("background: 1 shell".into());
        let c = reconcile(&[r.clone()], &quiet(120_000), NOW, &o);
        assert_eq!(c.len(), 1, "{c:?}");
        assert_eq!(c[0].to, Some(Status::Waiting));
        assert_eq!(c[0].detail.as_deref(), Some(hook::DETAIL_TURN_COMPLETE));
        assert_eq!(c[0].background_check.as_deref(), Some("%1"));
        // not quiet long enough, or output flowing: nothing to check
        for (age, out) in [(o.claude_stale_running_ms - 1, 120_000), (120_000, 0)] {
            let mut r = r.clone();
            r.status_updated_at = NOW - age;
            let c = reconcile(&[r], &quiet(out), NOW, &o);
            assert!(c.iter().all(|c| c.to.is_none()), "{c:?}");
        }
        // any other running claude (or one not set by a hook) is the usual
        // interrupted turn
        for (src, d) in [
            (StatusSource::Hook, None),
            (StatusSource::Hook, Some("startup")),
            (StatusSource::Tmux, Some("background: 1 shell")),
        ] {
            let mut r = r.clone();
            r.status_source = src;
            r.status_detail = d.map(str::to_string);
            let c = reconcile(&[r], &quiet(120_000), NOW, &o);
            assert_eq!(c[0].to, Some(Status::Idle), "{src} {d:?}");
            assert_eq!(c[0].background_check, None);
        }
    }

    /// Screens captured from Claude Code 2.1.322 (trimmed).
    const SCREEN_SHELL: &str = "● ok\n\n✻ Brewed for 2s · done 3:22 PM · 1 shell still running\n                      Update available! Run: mise upgrade claude  \n────────────────────────────────────────\n❯ Run `sleep 60` with Bash run_in_background\n────────────────────────────────────────\n  ⏸ manual mode on · 1 shell · ↓ to manage                    \n";
    const SCREEN_NONE: &str = "● The background sleep finished (1 shell, 2 agents).\n\n✻ Sautéed for 0s · done 3:29 PM\n────────────────────────────────────────\n❯ Run `sleep 60` in the background too\n────────────────────────────────────────\n  ⏸ manual mode on · ? for shortcuts\n";

    #[test]
    fn claude_footers_are_read_below_the_prompt_box() {
        assert!(claude_footer_shows_background(SCREEN_SHELL));
        assert!(!claude_footer_shows_background(SCREEN_NONE));
        let rule = "─".repeat(40);
        let screen = |footer: &str| format!("text\n{rule}\n❯ \n{rule}\n{footer}\n\n\n");
        for (footer, busy) in [
            // a draft in the prompt hides "↓ to manage", not the count
            ("  ⏸ manual mode on · 1 shell", true),
            ("  ⏵⏵ auto mode on · 2 shells · ↓ to manage", true),
            ("  ? for shortcuts · 3 agents", true),
            ("  ⏵⏵ accept edits on · 1 background agent", true),
            ("  1 workflow · 1 teammate", true),
            // the agent panel under the footer
            (
                "  ⏵⏵ auto mode on\n  ● main\n  ◯ general-purpose  Sleep 20  1 shell",
                true,
            ),
            ("  ⏵⏵ auto mode on (shift+tab to cycle)", false),
            ("  ⏵⏵ auto mode on · 1 monitor · ↓ to manage", false),
            ("  0 shells", false),
            (
                "  ◯ general-purpose  Sleep 20 then report  5s · ↓ 30.0k tokens",
                false,
            ),
        ] {
            assert_eq!(
                claude_footer_shows_background(&screen(footer)),
                busy,
                "{footer}"
            );
        }
        // the transcript above the prompt box does not count
        assert!(!claude_footer_shows_background(&format!(
            "started 2 shells\n{rule}\n❯ 1 shell\n{rule}\n  ? for shortcuts\n"
        )));
        // older Claude Code: a rounded prompt box
        assert!(claude_footer_shows_background(
            "╭──────────────────╮\n│ >                │\n╰──────────────────╯\n  ? for shortcuts · 1 shell\n"
        ));
        // no prompt box on screen (a full-screen dialog): none shown
        assert!(!claude_footer_shows_background(
            "Shell details\n  1 shell\n"
        ));
        assert!(!claude_footer_shows_background(""));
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
        // Claude reports its prompt through hooks.
        s.status_source = StatusSource::Hook;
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
            pane("as-bg", false, None, "claude", 0),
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
            // its turn ended, background work in flight: at its prompt
            claude_parent("bg", Status::Running, Some("background: 2 agents")),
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
        assert_eq!(woken, vec!["idle", "turn", "bg"]);
        assert_eq!(
            plans[0].items[0].1,
            "[agent-swarm from:kid] done status=ok summary=x"
        );
    }

    /// Review finding 2: a prompt the status pass only guessed (no output
    /// for 30 s, an adopted session) or a shell in the foreground is never
    /// typed into.
    #[test]
    fn wakes_need_a_hook_or_user_reported_prompt_and_no_foreground_shell() {
        let s = snap(vec![
            pane("as-p", false, None, "claude", 0),
            pane("as-sh", false, None, "bash", 0),
        ]);
        let mut p = claude_parent("p", Status::Idle, None);
        assert!(wakeable(&p, &s));
        p.status_source = StatusSource::User;
        assert!(wakeable(&p, &s), "acknowledged by the user");
        for src in [StatusSource::Tmux, StatusSource::System] {
            p.status_source = src;
            assert!(!wakeable(&p, &s), "{src}");
        }
        let mut sh = claude_parent("sh", Status::Idle, None);
        sh.tmux_session = "as-sh".into();
        assert!(!wakeable(&sh, &s), "a shell in the foreground");
        // the heuristic fallbacks produce tmux-sourced statuses
        let mut r = row("r", Tool::Claude, Status::Running, NOW - 120_000);
        r.status_source = StatusSource::Hook;
        let quiet = snap(vec![pane(
            "as-r",
            false,
            None,
            "claude",
            (NOW - 120_000) / 1000,
        )]);
        let c = reconcile(&[r], &quiet, NOW, &opts());
        assert_eq!(c[0].to, Some(Status::Idle));
        let mut after = claude_parent("r", Status::Idle, c[0].detail.as_deref());
        after.status_source = StatusSource::Tmux;
        assert!(!wakeable(&after, &quiet));
        // a turn with background work is at its prompt only as a hook says;
        // the finished turn the footer check settles on is the pass's guess
        let mut bg = claude_parent("bg", Status::Running, Some("background: 1 shell"));
        bg.tmux_session = "as-p".into();
        assert!(wakeable(&bg, &s));
        bg.status_source = StatusSource::Tmux;
        assert!(!wakeable(&bg, &s));
        let mut settled = claude_parent(
            "bg",
            Status::Waiting,
            Some(crate::core::hook::DETAIL_TURN_COMPLETE),
        );
        settled.tmux_session = "as-p".into();
        settled.status_source = StatusSource::Tmux;
        assert!(!wakeable(&settled, &s));
    }

    #[test]
    fn a_pass_refuses_a_schema_migrated_under_it() {
        let db = Db::open_in_memory().unwrap();
        let tmux = Tmux::new(
            "tmux",
            &format!("agent-swarm-unit-none-{}", std::process::id()),
            Duration::from_secs(5),
        );
        let engine = StatusEngine::new(&db, &tmux, ReconcileOptions::default());
        assert!(engine.dry_pass().is_ok());
        db.conn()
            .pragma_update(None, "user_version", db::SCHEMA_VERSION + 1)
            .unwrap();
        let e = engine.pass().unwrap_err().to_string();
        assert!(e.contains("restart"), "{e}");
    }

    /// Shells closed by their user are not recovered; failing tools are.
    #[test]
    fn a_shell_exit_clears_desired_running_a_tool_exit_keeps_it() {
        let mut sh = launched("sh", Tool::Shell, Status::Idle, NOW - 600_000);
        sh.tmux_session = "as-sh".into();
        let mut tool = launched(
            "t",
            Tool::Custom("x".into()),
            Status::Running,
            NOW - 600_000,
        );
        tool.tmux_session = "as-t".into();
        let mut killed = launched("k", Tool::Shell, Status::Idle, NOW - 600_000);
        killed.tmux_session = "as-k".into();
        let s = snap(vec![
            dead("as-sh", Some(130), None, NOW / 1000),
            dead("as-t", Some(1), None, NOW / 1000),
            dead("as-k", None, Some(9), NOW / 1000),
        ]);
        let c = reconcile(&[sh, tool, killed], &s, NOW, &opts());
        let keep: Vec<bool> = c
            .iter()
            .map(|c| c.death.as_ref().unwrap().verdict.keeps_desired_running())
            .collect();
        assert_eq!(keep, vec![false, true, true]);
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

    /// A row of the current schema: launched (gen 1) at `started`.
    fn launched(id: &str, tool: Tool, status: Status, started: i64) -> Session {
        let mut s = row(id, tool, status, started);
        s.launch_gen = 1;
        s.ended_gen = 0;
        s.desired_running = true;
        s.started_at = Some(started);
        s.launch_boot_id = crate::core::util::boot_id().map(str::to_string);
        s.launch_server_start = Some(NOW / 1000 - 3_600);
        s
    }

    fn dead(name: &str, status: Option<i32>, signal: Option<i32>, at_s: i64) -> PaneInfo {
        let mut p = pane(name, true, status, "x", 0);
        p.pid = None;
        p.dead_signal = signal;
        p.dead_time = Some(at_s);
        p.pane_id = format!("%{name}");
        p
    }

    #[test]
    fn every_open_launch_end_is_recorded_once_with_its_cause() {
        let rows = vec![
            launched("clean", Tool::Shell, Status::Idle, NOW - 3_600_000),
            launched("fail", Tool::Claude, Status::Running, NOW - 4_000),
            launched("sig", Tool::Claude, Status::Idle, NOW - 600_000),
            // a hook already said stopped (SessionEnd): still recorded
            launched("hooked", Tool::Claude, Status::Stopped, NOW - 600_000),
            launched("gone", Tool::Shell, Status::Idle, NOW - 600_000),
        ];
        let mut s = snap(vec![
            dead("as-clean", Some(0), None, NOW / 1000),
            dead("as-fail", Some(2), None, NOW / 1000),
            dead("as-sig", None, Some(9), NOW / 1000),
            dead("as-hooked", Some(0), None, NOW / 1000),
        ]);
        s.server_start = Some(NOW / 1000 - 3_600);
        let c = reconcile(&rows, &s, NOW, &opts());
        let causes: Vec<(String, Option<Status>, death::Cause, bool)> = c
            .iter()
            .map(|c| {
                let d = c.death.as_ref().unwrap();
                (c.session_id.clone(), c.to, d.verdict.cause, d.verdict.fast)
            })
            .collect();
        assert_eq!(
            causes,
            vec![
                (
                    "clean".into(),
                    Some(Status::Stopped),
                    death::Cause::CleanExit,
                    false
                ),
                (
                    "fail".into(),
                    Some(Status::Error),
                    death::Cause::ExitCode,
                    true
                ),
                (
                    "sig".into(),
                    Some(Status::Error),
                    death::Cause::Signal,
                    false
                ),
                (
                    "hooked".into(),
                    Some(Status::Stopped),
                    death::Cause::CleanExit,
                    false
                ),
                (
                    "gone".into(),
                    Some(Status::Stopped),
                    death::Cause::SessionGone,
                    false
                ),
            ]
        );
        assert_eq!(
            c[0].death.as_ref().unwrap().pane_id.as_deref(),
            Some("%as-clean")
        );
        assert_eq!(c[4].death.as_ref().unwrap().pane_id, None);
        // recorded launches are closed: nothing more to do
        let mut done = rows.clone();
        for (r, ch) in done.iter_mut().zip(&c) {
            r.ended_gen = r.launch_gen;
            r.status = ch.to.unwrap();
        }
        assert!(reconcile(&done, &snap(vec![]), NOW, &opts()).is_empty());
    }

    #[test]
    fn server_gone_and_reboot_are_told_apart() {
        let rows = vec![
            launched("a", Tool::Claude, Status::Idle, NOW - 600_000),
            launched("b", Tool::Shell, Status::Idle, NOW - 600_000),
        ];
        let none = TmuxSnapshot {
            server_running: false,
            taken_at_ms: NOW,
            ..TmuxSnapshot::default()
        };
        let c = reconcile(&rows, &none, NOW, &opts());
        let d = c[0].death.as_ref().unwrap();
        assert_eq!(d.verdict.cause, death::Cause::ServerGone);
        assert_eq!(c[0].detail.as_deref(), Some("tmux server exited"));
        assert!(d.verdict.keeps_desired_running());
        // only one session on the server: that session ended (and the
        // server exited with it, `exit-empty`)
        let c = reconcile(&rows[..1], &none, NOW, &opts());
        assert_eq!(
            c[0].death.as_ref().unwrap().verdict.cause,
            death::Cause::SessionGone
        );
        let mut other_boot = rows.clone();
        other_boot[0].launch_boot_id = Some("some-other-boot".into());
        if crate::core::util::boot_id().is_some() {
            let c = reconcile(&other_boot, &none, NOW, &opts());
            assert_eq!(
                c[0].death.as_ref().unwrap().verdict.cause,
                death::Cause::HostRebooted
            );
        }
    }

    #[test]
    fn adoption_reopens_the_launch() {
        let mut r = launched("a", Tool::Shell, Status::Stopped, NOW - 60_000);
        r.ended_gen = 1;
        let s = snap(vec![pane("as-a", false, None, "bash", NOW / 1000)]);
        let c = reconcile(&[r], &s, NOW, &opts());
        assert!(c[0].reopen);
        assert!(c[0].death.is_none());
    }

    #[test]
    fn deaths_are_written_with_cas_and_close_the_launch() {
        let db = Db::open_in_memory().unwrap();
        let mut p = launched("p", Tool::Claude, Status::Idle, NOW - 60_000);
        p.title = "parent".into();
        db.insert_session(&p).unwrap();
        let mut k = launched("k", Tool::Claude, Status::Stopped, NOW - 4_000);
        k.title = "kid".into();
        k.parent_id = Some("p".into());
        db.insert_session(&k).unwrap();
        let rows = vec![db.get_session("k").unwrap().unwrap()];
        let s = snap(vec![dead("as-k", Some(0), None, NOW / 1000)]);
        let mut changes = reconcile(&rows, &s, NOW, &opts());
        changes[0].death.as_mut().unwrap().tail = Some("last words".into());
        let applied = db.write(|tx| apply_changes_tx(tx, &changes, NOW)).unwrap();
        assert_eq!(applied.len(), 1);
        let k = db.get_session("k").unwrap().unwrap();
        assert_eq!(k.ended_gen, 1);
        assert!(!k.desired_running, "a clean exit is not revived");
        assert_eq!(k.status_detail.as_deref(), Some("process exited cleanly"));
        let deaths = db.deaths_for("k", 5).unwrap();
        assert_eq!(deaths.len(), 1);
        assert_eq!(deaths[0].cause, death::Cause::CleanExit);
        assert!(deaths[0].fast);
        assert_eq!(deaths[0].tail.as_deref(), Some("last words"));
        // the parent hears about it even though a hook had set `stopped`
        assert_eq!(db.peek_inbox("p").unwrap().len(), 1);
        // a second, concurrent pass loses the compare-and-set
        let again = db.write(|tx| apply_changes_tx(tx, &changes, NOW)).unwrap();
        assert!(again.is_empty());
        assert_eq!(db.deaths_for("k", 5).unwrap().len(), 1);
        assert_eq!(db.count_events("k", "status:stopped").unwrap(), 1);
    }

    #[test]
    fn death_records_are_bounded_per_session() {
        let db = Db::open_in_memory().unwrap();
        db.insert_session(&launched("k", Tool::Shell, Status::Idle, NOW))
            .unwrap();
        for g in 1..=(death::KEEP_PER_SESSION + 5) {
            db.write(|tx| {
                tx.execute(
                    "UPDATE sessions SET launch_gen = ?1, ended_gen = ?1 - 1 WHERE id = 'k'",
                    [g],
                )?;
                Ok(())
            })
            .unwrap();
            let v = death::classify(
                &PaneEnd::Exited {
                    status: Some(1),
                    signal: None,
                    dead_time_s: Some(NOW / 1000),
                },
                &LaunchFacts::default(),
                None,
                NOW,
            );
            assert!(
                db.record_death(
                    &NewDeath {
                        session_id: "k",
                        launch_gen: g,
                        verdict: &v,
                        started_at: None,
                        detected_at: NOW,
                        tail: None,
                        unit: None,
                        server_unit: None,
                        set_status: true,
                    },
                    None,
                )
                .unwrap()
            );
        }
        let all = db.deaths_for("k", 100).unwrap();
        assert_eq!(all.len() as i64, death::KEEP_PER_SESSION);
        assert_eq!(all[0].launch_gen, death::KEEP_PER_SESSION + 5);
        let counts = db.death_counts_since(0).unwrap();
        assert_eq!(
            counts,
            vec![(death::Cause::ExitCode, death::KEEP_PER_SESSION, 0)]
        );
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

    /// A start that recorded the pane tmux created is past the window the
    /// starting grace covers: its vanished session is ended at once.
    #[test]
    fn starting_grace_only_until_the_pane_is_recorded() {
        let mut r = row("a", Tool::Claude, Status::Starting, NOW - 1_000);
        r.launch_gen = 1;
        assert!(reconcile(&[r.clone()], &snap(vec![]), NOW, &opts()).is_empty());
        r.launch_pane_id = Some("%3".into());
        let c = reconcile(&[r], &snap(vec![]), NOW, &opts());
        assert_eq!(statuses(&c), vec![("a".into(), Some(Status::Stopped))]);
        assert!(c[0].death.is_some());
    }

    /// Rows still in their starting grace have not vanished: they never make
    /// another row's end look like "several sessions vanished at once".
    #[test]
    fn a_start_in_its_grace_is_not_a_vanished_session() {
        let mut gone = row("a", Tool::Shell, Status::Idle, NOW - 60_000);
        gone.launch_gen = 1;
        gone.started_at = Some(NOW - 60_000);
        gone.launch_server_start = Some(1);
        let mut starting = row("b", Tool::Shell, Status::Starting, NOW - 1_000);
        starting.launch_gen = 1;
        starting.launch_server_start = Some(1);
        let mut s = snap(vec![]);
        s.server_running = false;
        let c = reconcile(&[gone, starting], &s, NOW, &opts());
        assert_eq!(c.len(), 1);
        let d = c[0].death.as_ref().unwrap();
        assert_eq!(d.verdict.cause, death::Cause::SessionGone, "{d:?}");
    }

    /// Claude said it ended (SessionEnd) while its process is still exiting:
    /// the live pane is not adopted back (stopped -> idle -> stopped); its
    /// death is recorded when the pane dies. A closed launch with a live
    /// pane is still adopted.
    #[test]
    fn a_claude_that_reported_its_end_is_not_adopted_while_exiting() {
        let mut r = row("a", Tool::Claude, Status::Stopped, NOW - 60_000);
        r.status_source = StatusSource::Hook;
        r.launch_gen = 1;
        r.ended_gen = 0;
        let live = snap(vec![pane("as-a", false, None, "claude", NOW / 1000)]);
        assert!(reconcile(&[r.clone()], &live, NOW, &opts()).is_empty());
        let dead = snap(vec![pane("as-a", true, Some(0), "claude", NOW / 1000)]);
        let c = reconcile(&[r.clone()], &dead, NOW, &opts());
        assert!(c[0].death.is_some(), "{c:?}");
        r.ended_gen = 1;
        let c = reconcile(&[r], &live, NOW, &opts());
        assert!(c[0].reopen, "{c:?}");
    }

    /// Turning `[inbox] wake_parents` on after passes ran with it off never
    /// types the backlog: only items posted since are pending.
    #[test]
    fn enabling_wakes_later_skips_older_items() {
        let db = Db::open_in_memory().unwrap();
        db.insert_session(&sample("p", "parent")).unwrap();
        db.insert_session(&sample("c", "child")).unwrap();
        db.push_inbox("p", Some("c"), "done", "old", 1).unwrap();
        // always on: every pending item counts
        assert_eq!(wake_epoch(&db).unwrap(), i64::MIN);
        // a pass with waking off, then on again
        wakes_disabled(&db).unwrap();
        let epoch = wake_epoch(&db).unwrap();
        assert!(epoch > 1);
        assert!(db.pending_wakes_since(epoch).unwrap().is_empty());
        db.push_inbox("p", Some("c"), "done", "new", now_ms() + 1)
            .unwrap();
        let pending = db.pending_wakes_since(wake_epoch(&db).unwrap()).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].body, "new");
        // the epoch stays until waking is turned off again
        assert_eq!(wake_epoch(&db).unwrap(), epoch);
    }
}
