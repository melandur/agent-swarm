//! The status engine, death records and `recover`, tested by a sceptic.
//!
//! * Pure layer: property tests (proptest) of `status::reconcile`, the
//!   compare-and-set apply, hook launch generations, wake planning and the
//!   recover skip rule; `death::classify` over a full input matrix; every
//!   transition of the state table and every timing heuristic exactly at its
//!   boundary, with the clock going backwards and jumping forwards.
//! * Engine layer: `StatusEngine` passes against an in-memory database and a
//!   private tmux socket that never has a server.
//! * End to end: the real binary on private tmux sockets
//!   (`as-xsdr-<pid>-<n>`, killed on drop) with private XDG dirs, a private
//!   `HOME` and a fake `claude`. The user's default tmux server is never
//!   touched: every tmux call passes `-L`, `TMUX`/`TMUX_PANE` are removed from
//!   every child process, and a server this file starts by hand reads
//!   `-f /dev/null`. Servers run with `launch_as = "direct"`, so no systemd
//!   scope is created for them.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use agent_swarm::core::config::Config;
use agent_swarm::core::db::{Db, PendingWake};
use agent_swarm::core::death::{self, Cause, DeathRecord, LaunchFacts, PaneEnd};
use agent_swarm::core::hook::{self, Applied, BackgroundTask, HookEvent, HookPayload};
use agent_swarm::core::model::{Session, Status, StatusSource, Tool};
use agent_swarm::core::paths::Paths;
use agent_swarm::core::recover;
use agent_swarm::core::status::{
    self, Change, ReconcileOptions, StatusEngine, apply_changes_tx, reconcile,
};
use agent_swarm::core::tmux::{PaneInfo, Tmux, TmuxSnapshot};
use agent_swarm::core::util::{format_duration_ms, signal_name};
use agent_swarm::core::{Context, PassReport};
use proptest::prelude::*;
use serde_json::Value;

// ===========================================================================
// Pure fixtures
// ===========================================================================

/// A fixed "now" (ms) for pure tests; a multiple of 1000 so tmux's
/// one-second timestamps line up with it.
const NOW: i64 = 1_800_000_000_000;
/// A boot id that is never this host's.
const OTHER_BOOT: &str = "00000000-0000-4000-8000-0000000b0070";
const TURN_COMPLETE: &str = agent_swarm::core::hook::DETAIL_TURN_COMPLETE;
/// A turn that ended with background work in flight (status `running`).
const BACKGROUND: &str = "background: 1 agent, 1 shell";

fn opts() -> ReconcileOptions {
    ReconcileOptions::default()
}

/// tmux `start_time` (s) of "the" server in pure tests.
fn srv_start(now: i64) -> i64 {
    now / 1000 - 3_600
}

fn this_boot() -> Option<String> {
    agent_swarm::core::util::boot_id().map(str::to_string)
}

fn proptest_cfg(cases: u32) -> ProptestConfig {
    ProptestConfig {
        cases,
        // never write proptest-regressions files into the source tree
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

/// A session row of the current schema, launched once (gen 1); the launch
/// is open when the status is live.
fn row(i: usize, tool: Tool, status: Status, updated: i64) -> Session {
    Session {
        id: format!("s{i:03}"),
        title: format!("t{i:03}"),
        path: "/work".into(),
        group: None,
        tool,
        account: None,
        status,
        status_source: StatusSource::Tmux,
        status_detail: None,
        status_updated_at: updated,
        status_rev: 1,
        tmux_session: format!("as-{i:03}"),
        tool_session_id: None,
        tool_resumable: false,
        parent_id: None,
        created_at: 1,
        last_activity_at: Some(updated),
        archived_at: None,
        launch_gen: 1,
        desired_running: true,
        ended_gen: if status.is_live() { 0 } else { 1 },
        started_at: Some(updated),
        launch_boot_id: this_boot(),
        launch_server_start: Some(srv_start(updated.max(NOW))),
        launch_unit: None,
        launch_server_unit: None,
        launch_pane_id: None,
        launch_pane_pid: None,
        launch_pane_start: None,
        fork_from: None,
    }
}

fn alive(name: &str, cmd: &str, activity_s: i64) -> PaneInfo {
    PaneInfo {
        session_name: name.into(),
        window_index: 0,
        pane_index: 0,
        pane_id: format!("%{name}"),
        pid: Some(4_000),
        dead: false,
        dead_status: None,
        dead_signal: None,
        dead_time: None,
        current_command: cmd.into(),
        current_path: "/work".into(),
        activity: activity_s,
        attached: 0,
        width: 200,
        height: 50,
        pane_count: 1,
    }
}

fn dead(name: &str, status: Option<i32>, signal: Option<i32>, at_s: Option<i64>) -> PaneInfo {
    PaneInfo {
        dead: true,
        pid: None,
        dead_status: status,
        dead_signal: signal,
        dead_time: at_s,
        current_command: "x".into(),
        ..alive(name, "x", 0)
    }
}

fn snap(panes: Vec<PaneInfo>) -> TmuxSnapshot {
    TmuxSnapshot {
        server_running: true,
        taken_at_ms: NOW,
        sessions: panes
            .into_iter()
            .map(|p| (p.session_name.clone(), p))
            .collect(),
        server_start: Some(srv_start(NOW)),
        server_pid: Some(4_242),
    }
}

fn no_server() -> TmuxSnapshot {
    TmuxSnapshot {
        server_running: false,
        taken_at_ms: NOW,
        ..TmuxSnapshot::default()
    }
}

/// Fold applied changes into rows exactly like `StatusEngine::pass` does.
fn fold(rows: &mut [Session], changes: &[Change], now: i64) {
    for c in changes {
        let r = rows
            .iter_mut()
            .find(|r| r.id == c.session_id)
            .expect("change for a known row");
        if let Some(to) = c.to {
            r.status = to;
            r.status_source = StatusSource::Tmux;
            r.status_detail = c.detail.clone();
            r.status_updated_at = now;
            r.status_rev += 1;
        }
        if let Some(a) = c.last_activity_at {
            r.last_activity_at = Some(a);
        }
        if let Some(d) = &c.death {
            r.ended_gen = r.launch_gen;
            if !d.verdict.keeps_desired_running() {
                r.desired_running = false;
            }
        }
        if c.reopen {
            r.ended_gen = r.ended_gen.min(r.launch_gen - 1);
        }
    }
}

/// The single change for one row (or none).
fn one(r: Session, pane: Option<PaneInfo>, now: i64) -> Option<Change> {
    let s = snap(pane.into_iter().collect());
    let mut c = reconcile(&[r], &s, now, &opts());
    assert!(c.len() <= 1, "{c:?}");
    c.pop()
}

fn to_of(c: &Option<Change>) -> Option<Status> {
    c.as_ref().and_then(|c| c.to)
}

fn cause_of(c: &Option<Change>) -> Option<Cause> {
    c.as_ref()
        .and_then(|c| c.death.as_ref())
        .map(|d| d.verdict.cause)
}

// ===========================================================================
// Proptest strategies for rows and snapshots
// ===========================================================================

/// Time offsets (ms) with every boundary the engine uses, plus anything.
const DELTAS: [i64; 23] = [
    -3_600_000, -1_000, -1, 0, 1, 999, 1_000, 2_999, 3_000, 3_001, 4_999, 5_000, 5_001, 14_999,
    15_000, 15_001, 29_999, 30_000, 30_001, 60_000, 3_600_000, 28_800_000, 86_400_000,
];

fn delta() -> impl Strategy<Value = i64> {
    prop_oneof![
        3 => prop::sample::select(DELTAS.to_vec()),
        1 => -7_200_000i64..90_000_000,
    ]
}

const SOURCES: [StatusSource; 4] = [
    StatusSource::Hook,
    StatusSource::Tmux,
    StatusSource::User,
    StatusSource::System,
];

#[derive(Debug, Clone)]
enum PaneSpec {
    Missing,
    Alive {
        shell: bool,
        activity_ago: i64,
    },
    Dead {
        status: Option<i32>,
        signal: Option<i32>,
        died_ago: Option<i64>,
    },
}

fn pane_spec() -> impl Strategy<Value = PaneSpec> {
    prop_oneof![
        Just(PaneSpec::Missing),
        (any::<bool>(), delta()).prop_map(|(shell, activity_ago)| PaneSpec::Alive {
            shell,
            activity_ago
        }),
        (
            prop::option::of(prop::sample::select(vec![0, 1, 2, 127, 255])),
            prop::option::of(prop::sample::select(vec![1, 2, 9, 15])),
            prop::option::of(delta()),
        )
            .prop_map(|(status, signal, died_ago)| PaneSpec::Dead {
                status: if signal.is_some() { None } else { status },
                signal,
                died_ago,
            }),
    ]
}

#[derive(Debug, Clone)]
struct RowSpec {
    /// 0 claude, 1 shell, 2 custom
    tool: u8,
    status: Status,
    source: StatusSource,
    /// 0 none, 1 turn-complete, 2 permission_prompt, 3 other, 4 background
    detail: u8,
    age: i64,
    rev: i64,
    /// 0 never launched (gen 0), 1 open launch, 2 closed launch
    launch: u8,
    desired: bool,
    started_ago: Option<i64>,
    /// 0 unknown, 1 this boot, 2 another boot
    boot: u8,
    /// 0 unknown, 1 the current server, 2 an older server
    server: u8,
    activity_ago: Option<i64>,
    archived: bool,
    parent: Option<usize>,
    pane: PaneSpec,
}

fn row_spec() -> impl Strategy<Value = RowSpec> {
    (
        (
            0u8..3,
            prop::sample::select(Status::ALL.to_vec()),
            prop::sample::select(SOURCES.to_vec()),
            0u8..5,
            delta(),
            0i64..4,
            0u8..3,
            any::<bool>(),
        ),
        (
            prop::option::of(delta()),
            0u8..3,
            0u8..3,
            prop::option::of(delta()),
            prop::bool::weighted(0.2),
            prop::option::of(0usize..8),
            pane_spec(),
        ),
    )
        .prop_map(
            |(
                (tool, status, source, detail, age, rev, launch, desired),
                (started_ago, boot, server, activity_ago, archived, parent, pane),
            )| RowSpec {
                tool,
                status,
                source,
                detail,
                age,
                rev,
                launch,
                desired,
                started_ago,
                boot,
                server,
                activity_ago,
                archived,
                parent,
                pane,
            },
        )
}

fn tool_of(n: u8) -> Tool {
    match n {
        0 => Tool::Claude,
        1 => Tool::Shell,
        _ => Tool::Custom("x".into()),
    }
}

fn build_row(i: usize, sp: &RowSpec, now: i64) -> Session {
    let mut r = row(i, tool_of(sp.tool), sp.status, now - sp.age);
    r.status_source = sp.source;
    r.status_detail = match sp.detail {
        0 => None,
        1 => Some(TURN_COMPLETE.into()),
        2 => Some("permission_prompt".into()),
        3 => Some("startup".into()),
        _ => Some(BACKGROUND.into()),
    };
    r.status_rev = sp.rev;
    (r.launch_gen, r.ended_gen) = match sp.launch {
        0 => (0, 0),
        1 => (2, 1),
        _ => (2, 2),
    };
    r.desired_running = sp.desired;
    r.started_at = sp.started_ago.map(|a| now - a);
    r.launch_boot_id = match sp.boot {
        0 => None,
        1 => this_boot(),
        _ => Some(OTHER_BOOT.into()),
    };
    r.launch_server_start = match sp.server {
        0 => None,
        1 => Some(srv_start(now)),
        _ => Some(srv_start(now) - 7_200),
    };
    r.last_activity_at = sp.activity_ago.map(|a| now - a);
    r.archived_at = sp.archived.then_some(1);
    r.parent_id = sp.parent.filter(|p| *p < i).map(|p| format!("s{p:03}"));
    r
}

fn build_rows(specs: &[RowSpec], now: i64) -> Vec<Session> {
    specs
        .iter()
        .enumerate()
        .map(|(i, sp)| build_row(i, sp, now))
        .collect()
}

fn pane_of(i: usize, sp: &PaneSpec, now: i64) -> Option<PaneInfo> {
    let name = format!("as-{i:03}");
    match sp {
        PaneSpec::Missing => None,
        PaneSpec::Alive {
            shell,
            activity_ago,
        } => Some(alive(
            &name,
            if *shell { "bash" } else { "node" },
            (now - activity_ago).div_euclid(1000),
        )),
        PaneSpec::Dead {
            status,
            signal,
            died_ago,
        } => Some(dead(
            &name,
            *status,
            *signal,
            died_ago.map(|a| (now - a).div_euclid(1000)),
        )),
    }
}

fn snapshot_of(panes: Vec<PaneInfo>, now: i64, running: bool, newer: bool) -> TmuxSnapshot {
    let running = running || !panes.is_empty();
    TmuxSnapshot {
        server_running: running,
        taken_at_ms: now,
        server_start: running.then(|| srv_start(now) + if newer { 60 } else { 0 }),
        server_pid: running.then_some(4_242),
        sessions: panes
            .into_iter()
            .map(|p| (p.session_name.clone(), p))
            .collect(),
    }
}

fn build_snap(specs: &[RowSpec], now: i64, running: bool, newer: bool) -> TmuxSnapshot {
    let panes = specs
        .iter()
        .enumerate()
        .filter_map(|(i, sp)| pane_of(i, &sp.pane, now))
        .collect();
    snapshot_of(panes, now, running, newer)
}

fn is_open(r: &Session) -> bool {
    r.launch_open() || r.status.is_live()
}

/// Everything a reconcile result must satisfy, whatever the input.
/// A start whose tmux session may legitimately not exist yet: `starting`,
/// written at most the grace ago (a status more than a second "in the
/// future", after the clock was stepped back, is not: S4), and the start has
/// not recorded the pane tmux created yet.
fn in_starting_grace(r: &Session, now: i64, o: &ReconcileOptions) -> bool {
    r.status == Status::Starting
        && r.launch_pane_id.is_none()
        && (-status::CLOCK_SLACK_MS..o.starting_grace_ms).contains(&(now - r.status_updated_at))
}

fn check_reconcile(rows: &[Session], snap: &TmuxSnapshot, now: i64, changes: &[Change]) {
    let o = opts();
    let mut seen: HashSet<&str> = HashSet::new();
    let mut last_index: Option<usize> = None;
    for c in changes {
        let idx = rows
            .iter()
            .position(|r| r.id == c.session_id)
            .unwrap_or_else(|| panic!("change for a session not in the input: {c:?}"));
        assert!(
            seen.insert(&c.session_id),
            "two changes for {}",
            c.session_id
        );
        assert!(
            last_index.is_none_or(|l| idx > l),
            "changes are not in row order"
        );
        last_index = Some(idx);
        let r = &rows[idx];
        assert_eq!(c.from, r.status, "{c:?}");
        assert_eq!(c.expected_rev, r.status_rev, "{c:?}");
        assert_eq!(c.title, r.title);
        assert_eq!(c.parent_id, r.parent_id);
        assert!(
            c.to.is_some() || c.last_activity_at.is_some(),
            "empty change {c:?}"
        );
        let pane = snap.get(&r.tmux_session);
        let open = is_open(r);
        let age = now - r.status_updated_at;
        if !pane.is_some_and(|p| !p.dead) {
            assert!(c.background_check.is_none(), "{c:?}");
        }
        if let Some(d) = &c.death {
            assert!(open, "a death for a closed launch: {r:?}");
            assert_eq!(d.launch_gen, r.launch_gen, "a death for another launch");
            assert_eq!(c.to, Some(d.verdict.status));
            assert_eq!(c.detail.as_deref(), Some(d.verdict.detail.as_str()));
            assert!(matches!(d.verdict.status, Status::Stopped | Status::Error));
            assert_eq!(d.pane_id.is_some(), pane.is_some_and(|p| p.dead));
            assert_eq!(d.started_at, r.started_at);
            assert!(d.tail.is_none(), "tails are filled in by the pass");
            assert!(!c.reopen);
        }
        match pane {
            Some(p) if !p.dead => {
                assert!(c.death.is_none(), "a live pane got a death: {r:?}");
                if let Some(to) = c.to {
                    assert!(to.is_live(), "a live pane made {} {to}", r.id);
                }
                if c.reopen {
                    assert!(
                        r.status == Status::Stopped
                            || (r.status == Status::Error && r.status_source == StatusSource::Tmux),
                        "{r:?}"
                    );
                    assert!(age >= o.adopt_grace_ms);
                    assert_eq!(c.detail.as_deref(), Some("adopted live tmux session"));
                } else if r.tool == Tool::Claude {
                    // a quiet turn with background work (as a hook said)
                    // ends only after a check of its pane's footer
                    let background = r.status == Status::Running
                        && r.status_source == StatusSource::Hook
                        && r.status_detail.as_deref() == Some(BACKGROUND);
                    if let Some(to) = c.to {
                        let ok = (r.status == Status::Starting
                            && to == Status::Waiting
                            && age >= o.claude_ready_timeout_ms)
                            || (r.status == Status::Running
                                && !background
                                && to == Status::Idle
                                && age >= o.claude_stale_running_ms)
                            || (background
                                && to == Status::Waiting
                                && c.detail.as_deref() == Some(TURN_COMPLETE)
                                && age >= o.claude_stale_running_ms
                                && c.background_check.as_deref() == Some(p.pane_id.as_str()));
                        assert!(
                            ok,
                            "claude {} -> {to} without its fallback: {r:?}",
                            r.status
                        );
                    }
                }
                assert_eq!(
                    c.background_check.is_some(),
                    c.to.is_some()
                        && r.tool == Tool::Claude
                        && r.status == Status::Running
                        && r.status_source == StatusSource::Hook
                        && r.status_detail.as_deref() == Some(BACKGROUND)
                        && !c.reopen,
                    "{c:?} {r:?}"
                );
                if c.to.is_none() {
                    assert_eq!(c.last_activity_at, Some(p.activity * 1000));
                }
            }
            Some(_) => {
                assert!(c.last_activity_at.is_none(), "activity from a dead pane");
                assert!(!c.reopen);
                if c.death.is_none() {
                    assert!(!open);
                    assert!(c.to.is_some_and(|t| t != r.status), "{c:?}");
                }
            }
            None => {
                let d = c
                    .death
                    .as_ref()
                    .unwrap_or_else(|| panic!("a missing pane only ever ends a launch: {c:?}"));
                assert_eq!(d.verdict.status, Status::Stopped, "{d:?}");
                assert!(matches!(
                    d.verdict.cause,
                    Cause::SessionGone | Cause::ServerGone | Cause::HostRebooted
                ));
                assert!(!in_starting_grace(r, now, &o));
            }
        }
    }
    for r in rows.iter().filter(|r| !seen.contains(r.id.as_str())) {
        let open = is_open(r);
        match snap.get(&r.tmux_session) {
            None if open => assert!(
                in_starting_grace(r, now, &o),
                "an open launch without tmux was not ended: {r:?}"
            ),
            Some(p) if p.dead && open => panic!("a dead pane of an open launch was ignored: {r:?}"),
            _ => {}
        }
    }
}

// ===========================================================================
// Property tests: reconcile
// ===========================================================================

proptest! {
    #![proptest_config(proptest_cfg(512))]

    /// Shape of every result, then idempotence: a second pass over the same
    /// snapshot at the same time emits nothing, and neither does one after
    /// the dead panes whose deaths were recorded have been reaped.
    #[test]
    fn reconcile_invariants_and_idempotence(
        specs in prop::collection::vec(row_spec(), 0..8),
        running in any::<bool>(),
        newer in any::<bool>(),
    ) {
        let rows = build_rows(&specs, NOW);
        let s = build_snap(&specs, NOW, running, newer);
        let changes = reconcile(&rows, &s, NOW, &opts());
        check_reconcile(&rows, &s, NOW, &changes);

        let mut after = rows.clone();
        fold(&mut after, &changes, NOW);
        let again = reconcile(&after, &s, NOW, &opts());
        prop_assert!(again.is_empty(), "second pass emitted {again:?}");

        let mut reaped = s.clone();
        for c in changes.iter().filter(|c| c.death.as_ref().is_some_and(|d| d.pane_id.is_some())) {
            let name = &rows.iter().find(|r| r.id == c.session_id).unwrap().tmux_session;
            reaped.sessions.remove(name);
        }
        let later = reconcile(&after, &reaped, NOW, &opts());
        prop_assert!(later.is_empty(), "after reaping: {later:?}");
        // and much later, with the clock gone backwards or far forwards: a
        // launch whose end was recorded is never ended again
        for jump in [-3_600_000, 1, 28_800_000] {
            let late = reconcile(&after, &reaped, NOW + jump, &opts());
            for c in &late {
                let r = after.iter().find(|r| r.id == c.session_id).unwrap();
                if !is_open(r) {
                    prop_assert!(
                        c.death.is_none() && c.to.is_none_or(|t| t.is_live()),
                        "a closed launch was ended again after a clock jump of {jump}: {c:?}"
                    );
                }
            }
        }
    }

    /// A row's result only depends on the rows of the server it ran on (the
    /// one coupling is "several sessions of one server vanished at once"):
    /// rows of other servers can be dropped from the input without effect.
    #[test]
    fn a_rows_result_only_depends_on_rows_of_its_own_server(
        specs in prop::collection::vec(row_spec(), 1..8),
        running in any::<bool>(),
    ) {
        let rows = build_rows(&specs, NOW);
        let s = build_snap(&specs, NOW, running, false);
        let all = reconcile(&rows, &s, NOW, &opts());
        for r in &rows {
            let peers: Vec<Session> = rows
                .iter()
                .filter(|p| p.launch_server_start == r.launch_server_start)
                .cloned()
                .collect();
            let alone = reconcile(&peers, &s, NOW, &opts());
            let mine = |v: &[Change]| v.iter().find(|c| c.session_id == r.id).cloned();
            prop_assert_eq!(mine(&all), mine(&alone));
        }
    }
}

#[derive(Debug, Clone)]
struct Step {
    dt: i64,
    advance: Vec<bool>,
}

fn world() -> impl Strategy<Value = (Vec<RowSpec>, Vec<Step>)> {
    prop::collection::vec(row_spec(), 1..6).prop_flat_map(|specs| {
        let n = specs.len();
        let step = (
            delta(),
            prop::collection::vec(prop::bool::weighted(0.35), n),
        )
            .prop_map(|(dt, advance)| Step { dt, advance });
        (Just(specs), prop::collection::vec(step, 1..10))
    })
}

proptest! {
    #![proptest_config(proptest_cfg(384))]

    /// A sequence of passes over a world where each session only moves
    /// forward (alive, then dead, then gone; reaped once recorded), with the
    /// clock jumping in both directions: every launch end is recorded at most
    /// once, and a session reaches stopped/error at most once.
    #[test]
    fn stopped_is_emitted_at_most_once_over_any_timeline((specs, steps) in world()) {
        let n = specs.len();
        let mut rows = build_rows(&specs, NOW);
        let mut phase: Vec<u8> = specs
            .iter()
            .map(|s| match s.pane {
                PaneSpec::Alive { .. } => 0,
                PaneSpec::Dead { .. } => 1,
                PaneSpec::Missing => 2,
            })
            .collect();
        let mut died_at: Vec<i64> = vec![NOW - 1_000; n];
        let mut now = NOW;
        let mut deaths = vec![0usize; n];
        let mut terminal = vec![0usize; n];
        for st in &steps {
            now += st.dt;
            for i in 0..n {
                if st.advance[i] && phase[i] < 2 {
                    phase[i] += 1;
                    died_at[i] = now;
                }
            }
            let panes: Vec<PaneInfo> = (0..n)
                .filter_map(|i| {
                    let name = format!("as-{i:03}");
                    match (phase[i], &specs[i].pane) {
                        (0, PaneSpec::Alive { shell, .. }) => Some(alive(
                            &name,
                            if *shell { "bash" } else { "node" },
                            (now - 1_000).div_euclid(1000),
                        )),
                        (1, PaneSpec::Dead { status, signal, died_ago }) => Some(dead(
                            &name,
                            *status,
                            *signal,
                            died_ago.map(|a| (NOW - a).div_euclid(1000)),
                        )),
                        (1, _) => Some(dead(&name, Some((i % 2) as i32), None, Some(died_at[i].div_euclid(1000)))),
                        _ => None,
                    }
                })
                .collect();
            let mut s = snapshot_of(panes, now, false, false);
            s.server_start = s.server_running.then(|| srv_start(NOW));
            let changes = reconcile(&rows, &s, now, &opts());
            check_reconcile(&rows, &s, now, &changes);
            fold(&mut rows, &changes, now);
            for c in &changes {
                let i = rows.iter().position(|r| r.id == c.session_id).unwrap();
                if let Some(d) = &c.death {
                    deaths[i] += 1;
                    if d.pane_id.is_some() {
                        phase[i] = 2; // reaped by the pass
                    }
                }
                if matches!(c.to, Some(Status::Stopped | Status::Error)) {
                    terminal[i] += 1;
                }
            }
        }
        for i in 0..n {
            prop_assert!(deaths[i] <= 1, "{} recorded {} deaths", rows[i].id, deaths[i]);
            prop_assert!(terminal[i] <= 1, "{} stopped {} times", rows[i].id, terminal[i]);
        }
    }
}

// ===========================================================================
// Property tests: applying changes, hooks, wakes, the recover skip rule
// ===========================================================================

fn count(db: &Db, sql: &str) -> i64 {
    db.conn().query_row(sql, [], |r| r.get(0)).unwrap()
}

fn insert_all(db: &Db, rows: &[Session]) -> Vec<Session> {
    for r in rows {
        db.insert_session(r).unwrap();
    }
    db.list_sessions(true).unwrap()
}

proptest! {
    #![proptest_config(proptest_cfg(96))]

    /// Between the pass's read and its write, a hook or a restart (a new
    /// launch generation) lands on some rows: those rows are left exactly as
    /// the concurrent writer left them, every other change applies, deaths
    /// are written once per applied death for its own launch, and parents
    /// hear about every applied end.
    #[test]
    fn concurrent_writers_and_new_launches_always_win_over_a_pass(
        specs in prop::collection::vec(row_spec(), 1..7),
        touch in prop::collection::vec(0u8..3, 7),
        running in any::<bool>(),
        newer in any::<bool>(),
    ) {
        let db = Db::open_in_memory().unwrap();
        let rows = insert_all(&db, &build_rows(&specs, NOW));
        let s = build_snap(&specs, NOW, running, newer);
        let changes = reconcile(&rows, &s, NOW, &opts());
        let mut touched: HashSet<String> = HashSet::new();
        for (i, r) in rows.iter().enumerate() {
            match touch[i] {
                1 => {
                    // (e6a7226: refused, writing nothing, while the launch is open)
                    if db
                        .mark_starting(&r.id, None, false, r.launch_gen + 1, Some("launching"), NOW + 1)
                        .unwrap()
                    {
                        touched.insert(r.id.clone());
                    }
                }
                2 => {
                    db.set_status(&r.id, Status::Running, StatusSource::Hook, Some("hook"), NOW + 1)
                        .unwrap();
                    touched.insert(r.id.clone());
                }
                _ => {}
            }
        }
        let mid = db.list_sessions(true).unwrap();
        let applied = db.write(|tx| apply_changes_tx(tx, &changes, NOW)).unwrap();
        let after = db.list_sessions(true).unwrap();
        for c in &changes {
            prop_assert_eq!(applied.contains(c), !touched.contains(&c.session_id), "{:?}", c);
        }
        for (m, a) in mid.iter().zip(&after) {
            if touched.contains(&m.id) {
                prop_assert_eq!(m, a, "a concurrent write was overwritten");
            }
        }
        let applied_deaths: Vec<(&str, i64)> = applied
            .iter()
            .filter_map(|c| c.death.as_ref().map(|d| (c.session_id.as_str(), d.launch_gen)))
            .collect();
        prop_assert_eq!(count(&db, "SELECT COUNT(*) FROM session_deaths"), applied_deaths.len() as i64);
        for (id, g) in &applied_deaths {
            let recs = db.deaths_for(id, 10).unwrap();
            prop_assert_eq!(recs.len(), 1);
            prop_assert_eq!(recs[0].launch_gen, *g);
            let r = after.iter().find(|r| r.id == *id).unwrap();
            prop_assert_eq!(r.ended_gen, r.launch_gen, "the launch is closed with its death");
        }
        let mut expected: HashMap<String, Vec<String>> = HashMap::new();
        for c in &applied {
            if let (Some(to @ (Status::Stopped | Status::Error)), Some(p)) = (c.to, &c.parent_id) {
                if c.from != to || c.death.is_some() {
                    expected.entry(p.clone()).or_default().push(to.as_str().to_string());
                }
            }
        }
        for r in &after {
            let kinds: Vec<String> = db.peek_inbox(&r.id).unwrap().into_iter().map(|i| i.kind).collect();
            let want = expected.remove(&r.id).unwrap_or_default();
            prop_assert_eq!(kinds, want);
        }
    }
}

const EVENTS: [HookEvent; 9] = [
    HookEvent::SessionStart,
    HookEvent::UserPromptSubmit,
    HookEvent::PreToolUse,
    HookEvent::PostToolUse,
    HookEvent::PermissionRequest,
    HookEvent::Notification,
    HookEvent::Stop,
    HookEvent::StopFailure,
    HookEvent::SessionEnd,
];

fn payload() -> impl Strategy<Value = HookPayload> {
    (
        prop::option::of(prop::sample::select(vec![
            "startup", "resume", "clear", "compact",
        ])),
        prop::option::of(prop::sample::select(vec![
            "other", "clear", "resume", "logout",
        ])),
        prop::option::of(prop::sample::select(vec![
            "permission_prompt",
            "idle_prompt",
            "agent_needs_input",
        ])),
        prop::option::of(prop::sample::select(vec![
            "done\n===AGENT_SWARM_DONE=== status=ok summary=all good",
            "NEED: a token",
            "shall I go on?",
            "fine.",
        ])),
        prop::option::of(Just("rate_limit")),
        // fired inside a subagent
        prop::option::of(Just("a540466e40c15b879")),
        // background tasks: none, a running shell, a monitor only, a
        // finished subagent
        prop::sample::select(vec![
            &[][..],
            &[("shell", "running")][..],
            &[("monitor", "running")][..],
            &[("subagent", "completed")][..],
        ]),
    )
        .prop_map(|(source, reason, nt, msg, err, agent, bg)| HookPayload {
            session_id: Some("0f0f0f0f-0000-4000-8000-000000000001".into()),
            source: source.map(str::to_string),
            reason: reason.map(str::to_string),
            notification_type: nt.map(str::to_string),
            last_assistant_message: msg.map(str::to_string),
            error: err.map(str::to_string),
            agent_id: agent.map(str::to_string),
            background_tasks: bg
                .iter()
                .map(|(kind, status)| BackgroundTask {
                    kind: Some((*kind).into()),
                    status: Some((*status).into()),
                })
                .collect(),
            ..HookPayload::default()
        })
}

proptest! {
    #![proptest_config(proptest_cfg(256))]

    /// A hook carrying another launch generation never changes the row, the
    /// parent's inbox or the event log; and once tmux or the user declared
    /// the launch dead, only a SessionStart of the current launch may change
    /// it again.
    #[test]
    fn a_stale_launch_generation_never_changes_status(
        spec in row_spec(),
        ev in prop::sample::select(EVENTS.to_vec()),
        p in payload(),
        off in prop_oneof![-3i64..0, 1i64..4],
    ) {
        let db = Db::open_in_memory().unwrap();
        let mut parent = row(0, Tool::Claude, Status::Idle, NOW);
        parent.status_source = StatusSource::Hook;
        let mut kid = build_row(1, &spec, NOW);
        kid.parent_id = Some(parent.id.clone());
        kid.archived_at = None;
        insert_all(&db, &[parent.clone(), kid.clone()]);
        let kid = db.get_session(&kid.id).unwrap().unwrap();
        let events = db.event_count().unwrap();
        let o = hook::map_event(ev, &p);
        let res = hook::apply(&db, &kid.id, Some(kid.launch_gen + off), ev, &o, NOW + 5).unwrap();
        prop_assert_eq!(res, Applied::Stale);
        prop_assert_eq!(db.get_session(&kid.id).unwrap().unwrap(), kid.clone());
        prop_assert!(db.peek_inbox(&parent.id).unwrap().is_empty());
        prop_assert_eq!(db.event_count().unwrap(), events);

        let declared_dead = matches!(kid.status, Status::Stopped | Status::Error)
            && matches!(kid.status_source, StatusSource::Tmux | StatusSource::User);
        if declared_dead && ev != HookEvent::SessionStart {
            let res = hook::apply(&db, &kid.id, Some(kid.launch_gen), ev, &o, NOW + 6).unwrap();
            // (e6a7226: a hook of a launch whose end is recorded is stale)
            let want = if kid.launch_open() { Applied::IgnoredStopped } else { Applied::Stale };
            prop_assert_eq!(res, want);
            prop_assert_eq!(db.get_session(&kid.id).unwrap().unwrap(), kid);
            prop_assert!(db.peek_inbox(&parent.id).unwrap().is_empty());
        }
    }
}

/// What README "Parent notifications" says may be typed into: a live Claude
/// pane at its prompt, never archived.
fn wakeable_oracle(p: &Session, pane: Option<&PaneInfo>) -> bool {
    p.tool == Tool::Claude
        && p.archived_at.is_none()
        && (p.status == Status::Idle
            || (p.status == Status::Waiting && p.status_detail.as_deref() == Some(TURN_COMPLETE))
            || (p.status == Status::Running && p.status_detail.as_deref() == Some(BACKGROUND)))
        && pane.is_some_and(|p| !p.dead)
}

fn text_strategy() -> impl Strategy<Value = String> {
    prop::collection::vec(
        prop::sample::select(vec![
            'a', 'b', ' ', '\n', '\t', '\r', '\u{1b}', 'é', '漢', '|', '?',
        ]),
        0..420,
    )
    .prop_map(|v| v.into_iter().collect())
}

proptest! {
    #![proptest_config(proptest_cfg(256))]

    /// Planning wakes: only wakeable parents, every item of a wakeable
    /// parent exactly once, oldest first, as one clean line each.
    #[test]
    fn wake_plans_only_target_wakeable_parents_once_each(
        parents in prop::collection::vec(
            (0u8..3, prop::sample::select(Status::ALL.to_vec()), 0u8..5, prop::bool::weighted(0.2), 0u8..3),
            1..5,
        ),
        items in prop::collection::vec((0usize..6, 0u8..3, text_strategy(), prop::option::of(text_strategy())), 0..10),
    ) {
        let mut sessions = Vec::new();
        let mut panes = Vec::new();
        for (i, (tool, status, detail, archived, pane)) in parents.iter().enumerate() {
            let mut s = row(i, tool_of(*tool), *status, NOW);
            s.status_source = StatusSource::Hook;
            s.status_detail = match detail {
                0 => None,
                1 => Some(TURN_COMPLETE.into()),
                2 => Some("permission_prompt".into()),
                3 => Some("startup".into()),
                _ => Some(BACKGROUND.into()),
            };
            s.archived_at = archived.then_some(5);
            match pane {
                0 => {}
                1 => panes.push(alive(&s.tmux_session, "claude", NOW / 1000)),
                _ => panes.push(dead(&s.tmux_session, Some(1), None, Some(NOW / 1000))),
            }
            sessions.push(s);
        }
        let s = snap(panes);
        let pending: Vec<PendingWake> = items
            .iter()
            .enumerate()
            .map(|(k, (to, from, body, notice))| PendingWake {
                id: k as i64 + 1,
                session_id: format!("s{to:03}"),
                from_session_id: format!("kid-{from}"),
                kind: "stopped".into(),
                body: body.clone(),
                notice: notice.clone(),
                created_at: 1,
            })
            .collect();
        let plans = status::plan_wakes(&pending, &sessions, &s);
        let mut planned: Vec<i64> = Vec::new();
        for plan in &plans {
            let p = sessions.iter().find(|x| x.id == plan.parent_id).unwrap();
            prop_assert!(wakeable_oracle(p, s.get(&p.tmux_session)), "{p:?}");
            prop_assert_eq!(&plan.tmux_session, &p.tmux_session);
            prop_assert!(plan.items.windows(2).all(|w| w[0].0 < w[1].0), "not oldest first");
            for (id, text) in &plan.items {
                let w = &pending[(*id - 1) as usize];
                prop_assert_eq!(&w.session_id, &plan.parent_id);
                let prefix = format!("{} ", status::from_prefix(&w.from_session_id));
                prop_assert!(text.starts_with(&prefix), "{text:?}");
                prop_assert!(!text.chars().any(char::is_control), "{text:?}");
                prop_assert!(text.chars().count() <= prefix.chars().count() + 300);
                planned.push(*id);
            }
            let texts: Vec<&str> = plan.items.iter().map(|(_, t)| t.as_str()).collect();
            let line = status::compose_wake_line(&texts);
            prop_assert!(!line.chars().any(char::is_control), "{line:?}");
            prop_assert!(line.chars().count() <= 1_000 + 60, "{}", line.chars().count());
            let joined = texts.join(" | ");
            if joined.chars().count() <= 1_000 {
                prop_assert_eq!(line, joined);
            } else {
                prop_assert!(line.ends_with("more: agent-swarm inbox peek)"), "{line}");
            }
        }
        let mut want: Vec<i64> = pending
            .iter()
            .filter(|w| {
                sessions
                    .iter()
                    .find(|p| p.id == w.session_id)
                    .is_some_and(|p| wakeable_oracle(p, s.get(&p.tmux_session)))
            })
            .map(|w| w.id)
            .collect();
        planned.sort_unstable();
        want.sort_unstable();
        prop_assert_eq!(planned, want);
    }

    /// The recover skip rule: left alone exactly when the current launch and
    /// the one before it both died fast (consecutive generations).
    #[test]
    fn recover_skips_exactly_after_two_consecutive_fast_launch_deaths(
        current in 1i64..8,
        mut recs in prop::collection::vec((0i64..9, any::<bool>()), 0..6),
    ) {
        // newest first, as the database returns them
        recs.sort_by_key(|r| std::cmp::Reverse(r.0));
        let deaths: Vec<DeathRecord> = recs.iter().map(|(g, f)| record(*g, *f)).collect();
        let mut chain = 0;
        for d in &deaths {
            if d.launch_gen != current - chain as i64 || !d.fast {
                break;
            }
            chain += 1;
        }
        prop_assert_eq!(death::consecutive_fast_deaths(&deaths, current), chain);
        let mut s = row(0, Tool::Shell, Status::Error, NOW);
        s.launch_gen = current;
        prop_assert_eq!(recover::skip_reason(&s, &deaths).is_some(), chain >= 2);
    }
}

fn record(launch_gen: i64, fast: bool) -> DeathRecord {
    DeathRecord {
        id: launch_gen,
        session_id: "s".into(),
        launch_gen,
        cause: Cause::ExitCode,
        exit_status: Some(1),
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

// ===========================================================================
// Engine layer: passes against an in-memory store and a server-less socket
// ===========================================================================

/// A socket name nothing ever starts a server on.
fn serverless_tmux() -> Tmux {
    Tmux::new(
        "tmux",
        &format!("as-xsdr-none-{}", std::process::id()),
        Duration::from_secs(10),
    )
}

proptest! {
    #![proptest_config(proptest_cfg(32))]

    /// With no tmux server at all: archived rows are never touched, the
    /// report is exactly what the database holds afterwards, each launch end
    /// is recorded once over two passes, and parents hear about each end.
    #[test]
    fn engine_passes_leave_archived_rows_alone_and_report_what_they_wrote(
        specs in prop::collection::vec(row_spec(), 1..8),
    ) {
        let now = agent_swarm::core::util::now_ms();
        let db = Db::open_in_memory().unwrap();
        let before = insert_all(&db, &build_rows(&specs, now));
        let tmux = serverless_tmux();
        let engine = StatusEngine::new(&db, &tmux, ReconcileOptions::default());
        let mut applied = Vec::new();
        for _ in 0..2 {
            let r = engine.pass().unwrap();
            prop_assert!(r.tmux_error.is_none(), "{:?}", r.tmux_error);
            prop_assert!(!r.snapshot.as_ref().unwrap().server_running);
            let stored = db.list_sessions(true).unwrap();
            prop_assert_eq!(&r.sessions, &stored, "the report differs from the database");
            for b in before.iter().filter(|b| b.archived_at.is_some()) {
                prop_assert!(r.changes.iter().all(|c| c.session_id != b.id));
                prop_assert_eq!(stored.iter().find(|s| s.id == b.id).unwrap(), b);
            }
            applied.extend(r.changes);
        }
        let ends: Vec<&Change> = applied.iter().filter(|c| c.death.is_some()).collect();
        prop_assert_eq!(count(&db, "SELECT COUNT(*) FROM session_deaths"), ends.len() as i64);
        prop_assert_eq!(
            count(&db, "SELECT COUNT(DISTINCT session_id || ':' || launch_gen) FROM session_deaths"),
            ends.len() as i64,
            "a launch end was recorded twice"
        );
        let notified = applied
            .iter()
            .filter(|c| c.parent_id.is_some())
            .filter(|c| matches!(c.to, Some(t @ (Status::Stopped | Status::Error)) if c.from != t || c.death.is_some()))
            .count();
        prop_assert_eq!(count(&db, "SELECT COUNT(*) FROM inbox"), notified as i64);
    }
}

// ===========================================================================
// The state table, one transition at a time
// ===========================================================================

#[test]
fn every_transition_of_the_state_table() {
    let n = NOW;
    let s = |s: i64| s / 1000;
    // --- the tmux session is missing ---------------------------------------
    for st in [Status::Running, Status::Waiting, Status::Idle] {
        for tool in [Tool::Claude, Tool::Shell, Tool::Custom("x".into())] {
            let c = one(row(0, tool.clone(), st, n - 60_000), None, n);
            assert_eq!(to_of(&c), Some(Status::Stopped), "{tool} {st}");
            assert_eq!(cause_of(&c), Some(Cause::SessionGone), "{tool} {st}");
            assert_eq!(c.unwrap().detail.as_deref(), Some("tmux session gone"));
        }
    }
    assert!(one(row(0, Tool::Claude, Status::Starting, n - 4_999), None, n).is_none());
    assert_eq!(
        cause_of(&one(
            row(0, Tool::Claude, Status::Starting, n - 5_000),
            None,
            n
        )),
        Some(Cause::SessionGone)
    );
    // closed launches stay as they are
    for st in [Status::Stopped, Status::Error] {
        assert!(
            one(row(0, Tool::Shell, st, n - 60_000), None, n).is_none(),
            "{st}"
        );
    }
    // a hook said stopped, the launch is still open: its end is recorded
    let mut hooked = row(0, Tool::Claude, Status::Stopped, n - 60_000);
    hooked.status_source = StatusSource::Hook;
    hooked.ended_gen = 0;
    let c = one(hooked.clone(), None, n);
    assert_eq!(to_of(&c), Some(Status::Stopped));
    assert_eq!(cause_of(&c), Some(Cause::SessionGone));
    // a legacy row (no launch facts, gen 0) that was live is ended too
    let mut legacy = row(0, Tool::Shell, Status::Idle, n - 60_000);
    (legacy.launch_gen, legacy.ended_gen, legacy.started_at) = (0, 0, None);
    (legacy.launch_boot_id, legacy.launch_server_start) = (None, None);
    let c = one(legacy, None, n);
    assert_eq!(cause_of(&c), Some(Cause::SessionGone));
    assert_eq!(c.unwrap().death.unwrap().launch_gen, 0);

    // --- the pane is dead ------------------------------------------------------
    let ended = |status: Option<i32>, signal: Option<i32>, st: Status| {
        one(
            row(0, Tool::Claude, st, n - 60_000),
            Some(dead("as-000", status, signal, Some(s(n)))),
            n,
        )
    };
    for st in [
        Status::Starting,
        Status::Running,
        Status::Waiting,
        Status::Idle,
    ] {
        let c = ended(Some(0), None, st);
        assert_eq!(
            (to_of(&c), cause_of(&c)),
            (Some(Status::Stopped), Some(Cause::CleanExit))
        );
        let c = ended(Some(3), None, st);
        assert_eq!(
            (to_of(&c), cause_of(&c)),
            (Some(Status::Error), Some(Cause::ExitCode))
        );
        let c = ended(None, Some(15), st);
        assert_eq!(
            (to_of(&c), cause_of(&c)),
            (Some(Status::Error), Some(Cause::Signal))
        );
        assert_eq!(c.unwrap().detail.as_deref(), Some("killed by SIGTERM"));
        let c = ended(None, None, st);
        assert_eq!(
            c.unwrap().detail.as_deref(),
            Some("process exited (no exit status)")
        );
    }
    // already recorded (closed): only a disagreeing status is corrected
    let closed = |st: Status, status: Option<i32>| {
        one(
            row(0, Tool::Shell, st, n - 60_000),
            Some(dead("as-000", status, None, Some(s(n)))),
            n,
        )
    };
    assert!(closed(Status::Stopped, Some(0)).is_none());
    assert!(closed(Status::Error, Some(4)).is_none());
    let c = closed(Status::Stopped, Some(4)).unwrap();
    assert_eq!((c.to, c.death.is_none()), (Some(Status::Error), true));
    let c = closed(Status::Error, Some(0)).unwrap();
    assert_eq!((c.to, c.death.is_none()), (Some(Status::Stopped), true));

    // --- the pane is alive -----------------------------------------------------
    let live = |tool: Tool, st: Status, age: i64, cmd: &str, act_s: i64| {
        one(
            row(0, tool, st, n - age),
            Some(alive("as-000", cmd, act_s)),
            n,
        )
    };
    // shells: foreground command decides
    for st in [Status::Starting, Status::Running, Status::Waiting] {
        assert_eq!(
            to_of(&live(Tool::Shell, st, 0, "bash", s(n))),
            Some(Status::Idle),
            "{st}"
        );
    }
    for st in [Status::Starting, Status::Waiting, Status::Idle] {
        assert_eq!(
            to_of(&live(Tool::Shell, st, 0, "cargo", s(n))),
            Some(Status::Running),
            "{st}"
        );
    }
    assert!(live(Tool::Shell, Status::Idle, 0, "-zsh", s(n)).is_none());
    assert!(live(Tool::Shell, Status::Running, 0, "vim", s(n)).is_none());
    // custom tools: window activity decides
    let x = || Tool::Custom("x".into());
    assert_eq!(
        to_of(&live(x(), Status::Starting, 0, "x", s(n))),
        Some(Status::Running)
    );
    assert_eq!(
        to_of(&live(x(), Status::Running, 0, "x", s(n) - 60)),
        Some(Status::Idle)
    );
    // claude: hooks decide, except the two fallbacks
    for st in [
        Status::Running,
        Status::Waiting,
        Status::Idle,
        Status::Starting,
    ] {
        assert!(
            live(Tool::Claude, st, 1_000, "claude", s(n)).is_none(),
            "{st}"
        );
    }
    let c = live(Tool::Claude, Status::Starting, 15_000, "claude", s(n)).unwrap();
    assert_eq!(c.to, Some(Status::Waiting));
    assert!(c.detail.unwrap().contains("workspace trust"));
    let c = live(Tool::Claude, Status::Running, 30_000, "claude", s(n) - 30).unwrap();
    assert_eq!(c.to, Some(Status::Idle));
    assert_eq!(
        c.detail.as_deref(),
        Some("no output for a while (interrupted?)")
    );
    for st in [Status::Waiting, Status::Idle] {
        assert!(live(Tool::Claude, st, 3_600_000, "claude", s(n) - 3_600).is_none());
    }
    // stopped or tmux-error rows with a live pane are adopted after the grace
    for (st, src) in [
        (Status::Stopped, StatusSource::User),
        (Status::Stopped, StatusSource::System),
        (Status::Error, StatusSource::Tmux),
    ] {
        let mut r = row(0, Tool::Shell, st, n - 5_000);
        r.status_source = src;
        let c = one(r, Some(alive("as-000", "bash", s(n))), n).unwrap();
        assert_eq!((c.to, c.reopen), (Some(Status::Idle), true), "{st} {src}");
        assert_eq!(c.detail.as_deref(), Some("adopted live tmux session"));
        assert!(c.death.is_none());
    }
    // an error reported by a hook, the user or the system stays while alive
    for src in [StatusSource::Hook, StatusSource::User, StatusSource::System] {
        let mut r = row(0, Tool::Claude, Status::Error, n - 3_600_000);
        r.status_source = src;
        let c = one(r, Some(alive("as-000", "claude", s(n) - 3_600)), n);
        assert!(c.is_none_or(|c| c.to.is_none()), "{src}");
    }
    // adopting a claude row lands on idle; a custom tool on its activity
    let mut r = row(0, Tool::Claude, Status::Stopped, n - 60_000);
    r.ended_gen = 1;
    assert_eq!(
        to_of(&one(r, Some(alive("as-000", "claude", s(n))), n)),
        Some(Status::Idle)
    );
    let r = row(0, x(), Status::Stopped, n - 60_000);
    assert_eq!(
        to_of(&one(r, Some(alive("as-000", "x", s(n))), n)),
        Some(Status::Running)
    );
}

#[test]
fn timing_heuristics_flip_exactly_at_their_boundaries() {
    let n = NOW;
    let o = opts();
    assert_eq!(
        (
            o.starting_grace_ms,
            o.claude_ready_timeout_ms,
            o.claude_stale_running_ms,
            o.adopt_grace_ms,
            o.activity_window_ms,
            o.activity_write_ms
        ),
        (5_000, 15_000, 30_000, 5_000, 3_000, 30_000),
        "the documented defaults"
    );
    // starting grace for a session not visible in tmux yet: 5 s
    for (age, ends) in [
        (-1, false),
        (0, false),
        (4_999, false),
        (5_000, true),
        (5_001, true),
    ] {
        let c = one(row(0, Tool::Shell, Status::Starting, n - age), None, n);
        assert_eq!(c.is_some(), ends, "starting grace at {age} ms");
    }
    // claude starting -> waiting at 15 s without a hook
    let claude_alive = || Some(alive("as-000", "claude", n / 1000));
    for (age, flips) in [(14_999, false), (15_000, true), (15_001, true)] {
        let c = one(
            row(0, Tool::Claude, Status::Starting, n - age),
            claude_alive(),
            n,
        );
        assert_eq!(
            to_of(&c) == Some(Status::Waiting),
            flips,
            "ready timeout at {age} ms"
        );
    }
    // claude running -> idle: 30 s since the hook AND 30 s without output
    for (age, silent_ms, flips) in [
        (29_999, 30_000, false),
        (30_000, 29_000, false),
        (30_000, 30_000, true),
        (30_001, 31_000, true),
        (3_600_000, 29_000, false),
    ] {
        let p = alive("as-000", "claude", (n - silent_ms) / 1000);
        let c = one(row(0, Tool::Claude, Status::Running, n - age), Some(p), n);
        assert_eq!(
            to_of(&c) == Some(Status::Idle),
            flips,
            "stale running at {age}/{silent_ms}"
        );
    }
    // tmux activity has a one-second resolution: one ms past a whole second
    // of silence is not yet 30 s
    let p = alive("as-000", "claude", (n - 29_000) / 1000);
    assert!(
        one(
            row(0, Tool::Claude, Status::Running, n - 30_000),
            Some(p),
            n + 999
        )
        .is_none()
    );
    // adoption grace: 5 s
    for (age, adopts) in [(4_999, false), (5_000, true)] {
        let r = row(0, Tool::Shell, Status::Stopped, n - age);
        let c = one(r, Some(alive("as-000", "bash", n / 1000)), n);
        assert_eq!(c.is_some_and(|c| c.reopen), adopts, "adoption at {age} ms");
    }
    // custom tool activity window: running while the last output is <= 3 s old
    for (now, running) in [(n + 3_000, true), (n + 3_001, false)] {
        let r = row(0, Tool::Custom("x".into()), Status::Idle, n);
        let c = one(r, Some(alive("as-000", "x", n / 1000)), now);
        assert_eq!(
            to_of(&c) == Some(Status::Running),
            running,
            "activity window at {now}"
        );
    }
    // last_activity_at is only written when it advanced by >= 30 s
    for (prev_ago, writes) in [(29_999, false), (30_000, true)] {
        let mut r = row(0, Tool::Claude, Status::Idle, n);
        r.last_activity_at = Some(n - prev_ago);
        let c = one(r, Some(alive("as-000", "claude", n / 1000)), n);
        assert_eq!(c.is_some(), writes, "activity write at {prev_ago} ms");
        if let Some(c) = c {
            assert_eq!((c.to, c.last_activity_at), (None, Some(n)));
        }
    }
}

#[test]
fn adoption_is_a_one_way_reopening() {
    // adopted once, the launch is open again and the next pass is quiet
    let mut r = row(0, Tool::Shell, Status::Stopped, NOW - 60_000);
    r.ended_gen = 1;
    let s = snap(vec![alive("as-000", "bash", NOW / 1000)]);
    let mut rows = vec![r];
    let c = reconcile(&rows, &s, NOW, &opts());
    fold(&mut rows, &c, NOW);
    assert!(rows[0].launch_open());
    assert_eq!(rows[0].status, Status::Idle);
    assert!(reconcile(&rows, &s, NOW + 60_000, &opts()).is_empty());
    // and its end is then recorded against the same launch generation
    let gone = reconcile(&rows, &snap(vec![]), NOW + 61_000, &opts());
    assert_eq!(gone[0].death.as_ref().unwrap().launch_gen, 1);
}

#[test]
fn vanished_sessions_are_grouped_by_the_server_they_ran_on() {
    let mk = |i: usize, server: Option<i64>| {
        let mut r = row(i, Tool::Shell, Status::Idle, NOW - 600_000);
        r.launch_server_start = server;
        r
    };
    let old = Some(srv_start(NOW));
    let older = Some(srv_start(NOW) - 86_400);
    // two sessions of one server vanished with it; a third, of an older
    // server, was that server's only session
    let rows = vec![mk(0, old), mk(1, old), mk(2, older)];
    let c = reconcile(&rows, &no_server(), NOW, &opts());
    let causes: Vec<Cause> = c
        .iter()
        .map(|c| c.death.as_ref().unwrap().verdict.cause)
        .collect();
    assert_eq!(
        causes,
        vec![Cause::ServerGone, Cause::ServerGone, Cause::SessionGone]
    );
    assert!(
        c[2].death
            .as_ref()
            .unwrap()
            .verdict
            .summary
            .contains("only session")
    );
    // a session killed while its server runs on is only that session
    let s = snap(vec![alive("as-001", "bash", NOW / 1000)]);
    let c: Vec<Change> = reconcile(&rows[..2], &s, NOW, &opts())
        .into_iter()
        .filter(|c| c.death.is_some())
        .collect();
    assert_eq!(c.len(), 1);
    assert_eq!(
        c[0].death.as_ref().unwrap().verdict.cause,
        Cause::SessionGone
    );
    assert!(
        !c[0]
            .death
            .as_ref()
            .unwrap()
            .verdict
            .summary
            .contains("only session")
    );
    // a new server is up: everything of the old one is server_gone
    let mut fresh = snap(vec![alive("as-009", "bash", NOW / 1000)]);
    fresh.server_start = Some(srv_start(NOW) + 3_000);
    let c = reconcile(&rows[..2], &fresh, NOW, &opts());
    assert!(
        c.iter()
            .all(|c| c.death.as_ref().unwrap().verdict.cause == Cause::ServerGone)
    );
    // closed launches and starting rows in their grace never count as "others"
    let mut stopped = mk(1, old);
    (stopped.status, stopped.ended_gen) = (Status::Stopped, 1);
    let c = reconcile(&[mk(0, old), stopped], &no_server(), NOW, &opts());
    assert_eq!(c.len(), 1);
    assert_eq!(
        c[0].death.as_ref().unwrap().verdict.cause,
        Cause::SessionGone
    );
}

#[test]
fn a_large_forward_jump_ends_only_what_is_really_gone() {
    // suspend/resume: 8 h pass between two passes
    let later = NOW + 8 * 3_600_000;
    let mut starting = row(0, Tool::Claude, Status::Starting, NOW - 2_000);
    starting.started_at = Some(NOW - 2_000);
    let mut gone = row(1, Tool::Shell, Status::Idle, NOW - 2_000);
    gone.started_at = Some(NOW - 2_000);
    let mut quick = row(2, Tool::Shell, Status::Idle, NOW - 2_000);
    quick.started_at = Some(NOW - 2_000);
    let stopped = row(3, Tool::Shell, Status::Stopped, NOW - 2_000);
    let x = row(4, Tool::Custom("x".into()), Status::Running, NOW - 2_000);
    let rows = vec![starting, gone, quick, stopped, x];
    let s = snap(vec![
        alive("as-000", "claude", NOW / 1000),
        // as-001 vanished during the suspend
        dead("as-002", Some(1), None, Some(NOW / 1000 + 1)),
        alive("as-003", "bash", NOW / 1000),
        alive("as-004", "x", NOW / 1000),
    ]);
    let c = reconcile(&rows, &s, later, &opts());
    let by = |id: &str| c.iter().find(|c| c.session_id == id).cloned();
    // a live pane is never ended, whatever the clock says
    assert!(
        c.iter()
            .filter(|c| c.death.is_some())
            .all(|c| c.session_id == "s001" || c.session_id == "s002")
    );
    assert_eq!(to_of(&by("s000")), Some(Status::Waiting), "claude fallback");
    // noticed long after the start: the vanished session is not "fast"
    let g = by("s001").unwrap().death.unwrap();
    assert_eq!(g.verdict.cause, Cause::SessionGone);
    assert!(!g.verdict.fast);
    // a dead pane carries its own death time: still exactly 3 s, fast
    let q = by("s002").unwrap().death.unwrap();
    assert_eq!(q.verdict.uptime_ms, Some(3_000));
    assert!(q.verdict.fast);
    assert!(
        by("s003").unwrap().reopen,
        "a stopped row with a live pane is adopted"
    );
    assert_eq!(to_of(&by("s004")), Some(Status::Idle));
}

#[test]
fn a_clock_stepped_back_never_ends_or_adopts_anything_spuriously() {
    // every timestamp was written by a clock one hour ahead of the current one
    let back = NOW - 3_600_000;
    let rows = vec![
        row(0, Tool::Claude, Status::Starting, NOW),
        row(1, Tool::Claude, Status::Running, NOW),
        row(2, Tool::Shell, Status::Stopped, NOW),
        row(3, Tool::Claude, Status::Waiting, NOW),
    ];
    let s = snap(vec![
        alive("as-000", "claude", NOW / 1000),
        alive("as-001", "claude", NOW / 1000 - 120),
        alive("as-002", "bash", NOW / 1000),
        alive("as-003", "claude", NOW / 1000),
    ]);
    let c = reconcile(&rows, &s, back, &opts());
    assert!(
        c.iter().all(|c| c.to.is_none() && c.death.is_none()),
        "{c:?}"
    );
}

#[test]
fn a_clock_stepped_back_does_not_invent_fast_deaths() {
    let facts = LaunchFacts {
        started_at: Some(NOW),
        boot_id: None,
        server_start_s: None,
    };
    // the launch ran for 10 minutes, but the clock was stepped back by an
    // hour meanwhile: tmux reports a death time before the recorded start
    let v = death::classify(
        &PaneEnd::Exited {
            status: Some(1),
            signal: None,
            dead_time_s: Some((NOW - 3_000_000) / 1000),
        },
        &facts,
        None,
        NOW - 3_000_000,
    );
    assert!(!v.fast, "unknown uptime is not fast: {v:?}");
    assert_ne!(v.uptime_ms, Some(0), "{v:?}");
    let v = death::classify(
        &PaneEnd::Missing {
            server_running: true,
            server_start_s: None,
            with_others: false,
        },
        &facts,
        None,
        NOW - 3_000_000,
    );
    assert!(!v.fast, "{v:?}");
}

#[test]
fn a_clock_stepped_back_does_not_hide_a_vanished_starting_session() {
    // the row was written an hour "ahead"; its tmux session is gone: the end
    // must not wait an hour for the clock to catch up
    let c = one(
        row(0, Tool::Claude, Status::Starting, NOW),
        None,
        NOW - 3_600_000,
    );
    assert_eq!(cause_of(&c), Some(Cause::SessionGone));
}

#[test]
fn a_clock_stepped_back_does_not_make_an_idle_custom_tool_running() {
    // the tool's last output was before the clock went back by an hour
    let c = one(
        row(0, Tool::Custom("x".into()), Status::Idle, NOW - 3_600_000),
        Some(alive("as-000", "x", NOW / 1000)),
        NOW - 3_600_000,
    );
    assert!(c.is_none(), "{c:?}");
}

// ===========================================================================
// Death classification: the full input matrix
// ===========================================================================

struct Expected {
    cause: Cause,
    exit_status: Option<i32>,
    exit_signal: Option<i32>,
    died_at: Option<i64>,
    uptime_ms: Option<i64>,
    fast: bool,
    detail: String,
    only_session_note: bool,
}

/// The rules of README "Death records", written independently. `None`:
/// outside the meaningful domain (a death time before the start: covered by
/// the clock tests above).
fn expected_verdict(
    end: &PaneEnd,
    facts: &LaunchFacts<'_>,
    current: Option<&str>,
    now: i64,
) -> Option<Expected> {
    let fast_ms = death::FAST_DEATH_MS;
    match end {
        PaneEnd::Exited {
            status,
            signal,
            dead_time_s,
        } => {
            let died = dead_time_s.map_or(now, |s| s * 1000);
            let uptime = facts.started_at.map(|s| died - s);
            if uptime.is_some_and(|u| u < 0) {
                return None;
            }
            let (cause, exit_status, exit_signal, detail) = match (signal, status) {
                (Some(sig), _) => {
                    let name = signal_name(*sig);
                    let detail = if *sig == 9 {
                        format!("killed by {name} (OOM killer, systemd-oomd or kill -9)")
                    } else {
                        format!("killed by {name}")
                    };
                    (Cause::Signal, None, Some(*sig), detail)
                }
                (None, Some(0)) => (
                    Cause::CleanExit,
                    Some(0),
                    None,
                    "process exited cleanly".into(),
                ),
                (None, Some(c)) => (
                    Cause::ExitCode,
                    Some(*c),
                    None,
                    format!("process exited with status {c}"),
                ),
                (None, None) => (
                    Cause::ExitCode,
                    None,
                    None,
                    "process exited (no exit status)".into(),
                ),
            };
            Some(Expected {
                cause,
                exit_status,
                exit_signal,
                died_at: Some(died),
                uptime_ms: uptime,
                fast: uptime.is_some_and(|u| u < fast_ms),
                detail,
                only_session_note: false,
            })
        }
        PaneEnd::Missing {
            server_running,
            server_start_s,
            with_others,
        } => {
            let bound = facts.started_at.map(|s| now - s);
            if bound.is_some_and(|b| b < 0) {
                return None;
            }
            let rebooted = matches!((facts.boot_id, current), (Some(a), Some(b)) if a != b);
            let replaced = !server_running
                || match facts.server_start_s {
                    Some(a) => *server_start_s != Some(a),
                    None => matches!(
                        (server_start_s, facts.started_at),
                        (Some(s), Some(t)) if s * 1000 > t + 1_000
                    ),
                };
            let (cause, detail) = if rebooted {
                (Cause::HostRebooted, "host rebooted")
            } else if replaced && *with_others {
                (Cause::ServerGone, "tmux server exited")
            } else {
                (Cause::SessionGone, "tmux session gone")
            };
            Some(Expected {
                cause,
                exit_status: None,
                exit_signal: None,
                died_at: None,
                uptime_ms: None,
                fast: bound.is_some_and(|b| b < fast_ms),
                detail: detail.into(),
                only_session_note: cause == Cause::SessionGone && replaced,
            })
        }
        PaneEnd::LaunchFailed { error } => Some(Expected {
            cause: Cause::LaunchFailed,
            exit_status: None,
            exit_signal: None,
            died_at: Some(now),
            uptime_ms: Some(0),
            fast: true,
            detail: format!("launch failed: {error}"),
            only_session_note: false,
        }),
    }
}

#[test]
fn classify_follows_the_documented_rules_over_a_full_input_matrix() {
    let now = NOW;
    let now_s = now / 1000;
    let cur = "boot-current";
    let mut ends: Vec<PaneEnd> = Vec::new();
    for status in [
        None,
        Some(0),
        Some(1),
        Some(2),
        Some(127),
        Some(255),
        Some(-1),
    ] {
        for signal in [None, Some(1), Some(2), Some(9), Some(15), Some(64)] {
            for dt in [
                None,
                Some(now_s),
                Some(now_s - 14),
                Some(now_s - 15),
                Some(now_s - 16),
                Some(now_s - 7_200),
            ] {
                ends.push(PaneEnd::Exited {
                    status,
                    signal,
                    dead_time_s: dt,
                });
            }
        }
    }
    for server_running in [false, true] {
        for server_start_s in [
            None,
            Some(srv_start(now)),
            Some(srv_start(now) + 5),
            Some(now_s + 30),
        ] {
            for with_others in [false, true] {
                ends.push(PaneEnd::Missing {
                    server_running,
                    server_start_s,
                    with_others,
                });
            }
        }
    }
    ends.push(PaneEnd::LaunchFailed {
        error: "boom".into(),
    });
    let starts = [
        None,
        Some(now),
        Some(now - 999),
        Some(now - 1_000),
        Some(now - 14_999),
        Some(now - 15_000),
        Some(now - 15_001),
        Some(now - 7_200_000),
        Some(now - 7_200_000 - 999),
    ];
    let mut checked = 0;
    for end in &ends {
        for started_at in starts {
            for boot_id in [None, Some(cur), Some("boot-other")] {
                for server_start_s in [None, Some(srv_start(now))] {
                    for current in [None, Some(cur)] {
                        let facts = LaunchFacts {
                            started_at,
                            boot_id,
                            server_start_s,
                        };
                        let Some(e) = expected_verdict(end, &facts, current, now) else {
                            continue;
                        };
                        let v = death::classify(end, &facts, current, now);
                        let ctx = format!("{end:?} {facts:?} current={current:?}: {v:?}");
                        assert_eq!(v.cause, e.cause, "{ctx}");
                        assert_eq!(v.exit_status, e.exit_status, "{ctx}");
                        assert_eq!(v.exit_signal, e.exit_signal, "{ctx}");
                        assert_eq!(v.died_at, e.died_at, "{ctx}");
                        assert_eq!(v.uptime_ms, e.uptime_ms, "{ctx}");
                        assert_eq!(v.fast, e.fast, "{ctx}");
                        assert_eq!(v.detail, e.detail, "{ctx}");
                        let status = match e.cause {
                            Cause::ExitCode | Cause::Signal | Cause::LaunchFailed => Status::Error,
                            _ => Status::Stopped,
                        };
                        assert_eq!(v.status, status, "{ctx}");
                        assert_eq!(
                            v.keeps_desired_running(),
                            e.cause != Cause::CleanExit,
                            "{ctx}"
                        );
                        assert!(v.summary.starts_with(&v.detail), "{ctx}");
                        assert_eq!(v.summary.ends_with(" (fast)"), v.fast, "{ctx}");
                        assert_eq!(
                            v.summary.contains("only session"),
                            e.only_session_note,
                            "{ctx}"
                        );
                        if let (Some(u), false) = (v.uptime_ms, e.cause == Cause::LaunchFailed) {
                            if u < 1_000 {
                                assert!(v.summary.contains(" within a second"), "{ctx}");
                            } else {
                                let after = format!(" after {}", format_duration_ms(u));
                                assert!(v.summary.contains(&after), "{ctx}");
                            }
                        }
                        // the stored cause round-trips
                        assert_eq!(Cause::parse(v.cause.as_str()), Some(v.cause));
                        checked += 1;
                    }
                }
            }
        }
    }
    assert!(checked > 15_000, "only {checked} cases");
}

#[test]
fn the_fast_flag_flips_at_fifteen_seconds_to_the_millisecond() {
    let facts = |ago: i64| LaunchFacts {
        started_at: Some(NOW - ago),
        boot_id: None,
        server_start_s: None,
    };
    let exited = PaneEnd::Exited {
        status: Some(1),
        signal: None,
        dead_time_s: Some(NOW / 1000),
    };
    let missing = PaneEnd::Missing {
        server_running: true,
        server_start_s: None,
        with_others: false,
    };
    for (ago, fast) in [(14_999, true), (15_000, false), (15_001, false), (0, true)] {
        for end in [&exited, &missing] {
            let v = death::classify(end, &facts(ago), None, NOW);
            assert_eq!(v.fast, fast, "{ago} ms {end:?}: {v:?}");
        }
    }
    // tmux's dead time has a one-second resolution: a pane that died 15.9 s
    // after its start (recorded mid-second) counts from the whole second
    let v = death::classify(
        &PaneEnd::Exited {
            status: Some(1),
            signal: None,
            dead_time_s: Some((NOW + 15_900) / 1000),
        },
        &LaunchFacts {
            started_at: Some(NOW + 500),
            ..LaunchFacts::default()
        },
        None,
        NOW + 20_000,
    );
    assert_eq!(v.uptime_ms, Some(14_500));
    assert!(v.fast);
    // summaries
    let s = |ago: i64| death::classify(&exited, &facts(ago), None, NOW).summary;
    assert_eq!(
        s(999),
        "process exited with status 1 within a second (fast)"
    );
    assert_eq!(s(1_000), "process exited with status 1 after 1s (fast)");
    assert_eq!(s(59_999), "process exited with status 1 after 59s");
    assert_eq!(s(60_000), "process exited with status 1 after 1m 00s");
    assert_eq!(
        death::classify(&missing, &facts(3_000), None, NOW).summary,
        "tmux session gone within 3s of the start (fast)"
    );
}

#[test]
fn death_labels_and_tails() {
    let mut d = record(1, true);
    for (cause, status, signal, label) in [
        (Cause::CleanExit, Some(0), None, "clean exit, fast"),
        (Cause::ExitCode, Some(255), None, "exit 255, fast"),
        (Cause::ExitCode, None, None, "exited, fast"),
        (Cause::Signal, None, Some(15), "SIGTERM, fast"),
        (Cause::Signal, None, Some(64), "signal 64, fast"),
        (Cause::SessionGone, None, None, "session gone, fast"),
        (Cause::ServerGone, None, None, "server exit, fast"),
        (Cause::HostRebooted, None, None, "reboot, fast"),
        (Cause::LaunchFailed, None, None, "launch failed"),
    ] {
        (d.cause, d.exit_status, d.exit_signal) = (cause, status, signal);
        assert_eq!(d.short_label(), label);
    }
    // the dead banner and trailing blank rows go, everything else stays
    let raw = "a\n\n  b  \n[agent-swarm] pane exited (status 3) - press C-q to leave\n\n\n";
    assert_eq!(death::clean_tail(raw, 40), "a\n\n  b  ");
    assert_eq!(death::clean_tail("", 40), "");
    assert_eq!(death::clean_tail("\n\n", 40), "");
    let many: String = (1..=100).map(|i| format!("l{i}\n")).collect();
    let t = death::clean_tail(&many, death::TAIL_LINES);
    assert_eq!(t.lines().count(), 40);
    assert_eq!(t.lines().next(), Some("l61"));
}

#[test]
fn wakeable_follows_the_documented_rules_for_every_state() {
    let details = [
        None,
        Some(TURN_COMPLETE),
        Some("permission_prompt"),
        Some("elicitation_dialog"),
        Some("startup"),
        Some(BACKGROUND),
    ];
    let mut n = 0;
    for tool in [Tool::Claude, Tool::Shell, Tool::Custom("x".into())] {
        for st in Status::ALL {
            for detail in details {
                for archived in [false, true] {
                    for pane in 0..3 {
                        let mut p = row(0, tool.clone(), st, NOW);
                        p.status_source = StatusSource::Hook;
                        p.status_detail = detail.map(str::to_string);
                        p.archived_at = archived.then_some(1);
                        let s = snap(match pane {
                            0 => vec![],
                            1 => vec![alive("as-000", "claude", NOW / 1000)],
                            _ => vec![dead("as-000", Some(0), None, None)],
                        });
                        assert_eq!(
                            status::wakeable(&p, &s),
                            wakeable_oracle(&p, s.get("as-000")),
                            "{tool} {st} {detail:?} archived={archived} pane={pane}"
                        );
                        n += 1;
                    }
                }
            }
        }
    }
    assert_eq!(n, 3 * 6 * 6 * 2 * 3);
}

#[test]
fn known_a_heuristically_idle_claude_is_not_typed_into() {
    let mut p = row(0, Tool::Claude, Status::Idle, NOW);
    p.status_source = StatusSource::Tmux;
    p.status_detail = Some("no output for a while (interrupted?)".into());
    let s = snap(vec![alive("as-000", "claude", NOW / 1000 - 40)]);
    assert!(!status::wakeable(&p, &s));
}

#[test]
fn apply_survives_a_parent_removed_between_read_and_write() {
    let db = Db::open_in_memory().unwrap();
    let parent = row(0, Tool::Claude, Status::Idle, NOW);
    let mut kid = row(1, Tool::Shell, Status::Idle, NOW - 60_000);
    kid.parent_id = Some(parent.id.clone());
    let rows = insert_all(&db, &[parent.clone(), kid]);
    let changes = reconcile(&rows[1..], &no_server(), NOW, &opts());
    assert_eq!(changes.len(), 1);
    db.delete_session(&parent.id, NOW).unwrap();
    let applied = db.write(|tx| apply_changes_tx(tx, &changes, NOW)).unwrap();
    assert_eq!(applied.len(), 1, "the death is still recorded");
    assert_eq!(db.deaths_for("s001", 5).unwrap().len(), 1);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM inbox"), 0);
}

// ===========================================================================
// End-to-end harness: a private copy of tests/common with its own socket
// prefix; the fake scripts live in each test's temp dir, so nothing
// outlives a test.
// ===========================================================================

const BIN: &str = env!("CARGO_BIN_EXE_agent-swarm");
static COUNTER: AtomicUsize = AtomicUsize::new(0);

/// A fake Claude Code: records argv/env, runs the hook commands from the
/// `--settings` file like Claude would, echoes input lines.
const FAKE_CLAUDE: &str = r#"#!/bin/sh
[ "$1" = "--probe" ] && exit 0
log="$AGENT_SWARM_DATA_DIR/fake-args-$AGENT_SWARM_SESSION_ID"
printf '%s\n' "$@" > "$log"
settings=""; sid=""; source="startup"
while [ $# -gt 0 ]; do
  case "$1" in
    --settings) settings="$2"; shift 2;;
    --session-id) sid="$2"; shift 2;;
    --resume) sid="$2"; source="resume"; shift 2;;
    *) shift;;
  esac
done
hook() {
  cmd=$(grep '"command":' "$settings" | grep " hook $1 " | sed 's/^ *"command": "//; s/",\{0,1\} *$//')
  out=$(printf '%s' "$2" | sh -c "$cmd")
  if [ -n "$out" ]; then echo "HOOK PRINTED: $out"; fi
}
hook SessionStart "{\"session_id\":\"$sid\",\"hook_event_name\":\"SessionStart\",\"source\":\"$source\"}"
echo "fake-claude ready ($source)"
rule="────────────────────────────────────────"
footer() { printf '%s\n' "$rule" "> " "$rule" "  >> auto mode on$1"; }
while IFS= read -r line; do
  case "$line" in
    # background work stopped from Claude's task list: no hook fires
    bgstop*) echo "stopped: $line"; footer ""; continue;;
  esac
  hook UserPromptSubmit "{\"session_id\":\"$sid\",\"hook_event_name\":\"UserPromptSubmit\",\"prompt\":\"x\"}"
  echo "got: $line"
  case "$line" in
    exit) hook SessionEnd "{\"session_id\":\"$sid\",\"reason\":\"other\"}"; exit 0;;
    perm*) hook Notification "{\"session_id\":\"$sid\",\"notification_type\":\"permission_prompt\",\"message\":\"needs permission\"}";;
    # the turn ends with a background shell in flight
    bg*) hook Stop "{\"session_id\":\"$sid\",\"last_assistant_message\":\"ok\",\"background_tasks\":[{\"id\":\"b1\",\"type\":\"shell\",\"status\":\"running\",\"command\":\"sleep 60\"}],\"session_crons\":[]}"
         footer " · 1 shell · ↓ to manage";;
    *) hook Stop "{\"session_id\":\"$sid\",\"last_assistant_message\":\"ok\"}";;
  esac
done
"#;

/// A "claude" that never fires hooks (like one stuck at a trust dialog).
const SILENT_CLAUDE: &str =
    "#!/bin/sh\n[ \"$1\" = \"--probe\" ] && exit 0\necho 'silent claude'\nexec sleep 60\n";

/// First on PATH: fails loudly if anything tries to run the real Claude.
const GUARD_CLAUDE: &str = "#!/bin/sh\n[ \"$1\" = \"--probe\" ] && exit 0\necho 'the real claude must never run in tests' >&2\nexit 97\n";

/// A tool whose launches die at once while `<root>/die` exists, and stay up
/// otherwise.
const FLIP_TOOL: &str = "[tools.flip]\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"if [ -e @ROOT@/die ]; then echo flip-dying; exit 1; fi; exec sleep 600\"]\n";

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

fn unix_now_s() -> i64 {
    agent_swarm::core::util::now_ms() / 1000
}

fn write_exec(path: &Path, text: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    // A freshly written script can fail with ETXTBSY while another test
    // thread is between fork and exec; probe until it runs.
    for _ in 0..200 {
        match Command::new(path).arg("--probe").status() {
            Ok(s) if s.success() => return,
            Ok(s) => panic!("probe of {} failed: {s}", path.display()),
            Err(e) if e.raw_os_error() == Some(26) => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => panic!("probe of {}: {e}", path.display()),
        }
    }
    panic!("could not execute {}", path.display());
}

fn socket_file(socket: &str) -> PathBuf {
    use std::os::unix::fs::MetadataExt;
    let uid = std::fs::metadata("/proc/self")
        .map(|m| m.uid())
        .unwrap_or(0);
    let base = std::env::var_os("TMUX_TMPDIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    base.join(format!("tmux-{uid}")).join(socket)
}

/// Kills a helper process when the test ends, however it ends.
struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct Env {
    root: tempfile::TempDir,
    socket: String,
    work: PathBuf,
}

impl Env {
    fn new() -> Env {
        Env::build("", false)
    }

    fn with_config(extra: &str) -> Env {
        Env::build(extra, false)
    }

    /// `extra` goes at the top of config.toml (`@ROOT@` is the temp root);
    /// `silent`: `claude` is the fake that never fires a hook.
    fn build(extra: &str, silent: bool) -> Env {
        let root = tempfile::Builder::new()
            .prefix("as-xsdr-")
            .tempdir()
            .unwrap();
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let socket = format!("as-xsdr-{}-{n}", std::process::id());
        for d in ["config", "data", "cache", "home", "work", "bin", "fake"] {
            std::fs::create_dir_all(root.path().join(d)).unwrap();
        }
        let fake = root.path().join("fake/claude-fake");
        // The interpreter is a `claude-sh` symlink to /bin/sh, so tmux's
        // `pane_current_command` is not a shell name, like the real Claude
        // Code's (e6a7226: wakes are never typed into a shell).
        let interp = root.path().join("fake/claude-sh");
        std::os::unix::fs::symlink("/bin/sh", &interp).unwrap();
        let script = if silent { SILENT_CLAUDE } else { FAKE_CLAUDE };
        write_exec(
            &fake,
            &script.replacen("#!/bin/sh", &format!("#!{}", interp.display()), 1),
        );
        write_exec(&root.path().join("bin/claude"), GUARD_CLAUDE);
        let extra = extra.replace("@ROOT@", &root.path().to_string_lossy());
        let config = format!(
            "default_tool = \"shell\"\n{extra}\n\
             [tmux]\nsocket_name = \"{socket}\"\nload_user_config = false\nsend_enter_delay_ms = 50\n\
             command_timeout_ms = 10000\nlaunch_as = \"direct\"\n\
             [tools.shell]\ncommand = \"/bin/sh\"\n\
             [tools.claude]\ncommand = \"{}\"\n",
            fake.display()
        );
        std::fs::write(root.path().join("config/config.toml"), config).unwrap();
        let work = root.path().join("work").canonicalize().unwrap();
        Env { root, socket, work }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.root.path().join(rel)
    }

    fn data_dir(&self) -> PathBuf {
        self.path("data")
    }

    fn w(&self) -> String {
        self.work.to_string_lossy().into_owned()
    }

    fn set_launch_as(&self, how: &str) {
        let p = self.path("config/config.toml");
        let text = std::fs::read_to_string(&p).unwrap();
        let text = text.replace("launch_as = \"direct\"", &format!("launch_as = \"{how}\""));
        std::fs::write(&p, text).unwrap();
    }

    fn cmd(&self) -> Command {
        let mut c = Command::new(BIN);
        let path = format!(
            "{}:{}",
            self.path("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        c.env("AGENT_SWARM_CONFIG_DIR", self.path("config"))
            .env("AGENT_SWARM_DATA_DIR", self.data_dir())
            .env("AGENT_SWARM_CACHE_DIR", self.path("cache"))
            .env("AGENT_SWARM_SOCKET", &self.socket)
            .env("HOME", self.path("home"))
            .env("PATH", path)
            .env("NO_COLOR", "1")
            .env("SHELL", "/bin/sh")
            .env_remove("AGENT_SWARM_SESSION_ID")
            .env_remove("AGENT_SWARM_BIN")
            .env_remove("AGENT_SWARM_LOG")
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_CACHE_HOME")
            .stdin(Stdio::null());
        c
    }

    fn output(&self, args: &[&str]) -> Output {
        self.cmd().args(args).output().unwrap()
    }

    fn run(&self, args: &[&str]) -> String {
        let o = self.output(args);
        assert!(
            o.status.success(),
            "agent-swarm {args:?} failed ({}):\nstdout: {}\nstderr: {}",
            o.status,
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
        String::from_utf8_lossy(&o.stdout).into_owned()
    }

    /// Run and require failure; returns stderr.
    fn run_fail(&self, args: &[&str]) -> String {
        let o = self.output(args);
        assert!(
            !o.status.success(),
            "agent-swarm {args:?} unexpectedly succeeded:\n{}",
            String::from_utf8_lossy(&o.stdout)
        );
        String::from_utf8_lossy(&o.stderr).into_owned()
    }

    fn json(&self, args: &[&str]) -> Value {
        let mut a = vec!["--json"];
        a.extend_from_slice(args);
        let out = self.run(&a);
        serde_json::from_str(&out).unwrap_or_else(|e| panic!("bad json from {args:?}: {e}\n{out}"))
    }

    /// `--json` run whatever the exit status: (success, value).
    fn json_status(&self, args: &[&str]) -> (bool, Value) {
        let mut a = vec!["--json"];
        a.extend_from_slice(args);
        let o = self.output(&a);
        let v = serde_json::from_slice(&o.stdout).unwrap_or_else(|e| {
            panic!(
                "bad json from {args:?}: {e}\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr)
            )
        });
        (o.status.success(), v)
    }

    /// `tmux -L <private socket>`: never the default server. A server
    /// started through here reads no user config (`-f /dev/null`).
    fn tmux(&self, args: &[&str]) -> Output {
        Command::new("tmux")
            .arg("-L")
            .arg(&self.socket)
            .arg("-f")
            .arg("/dev/null")
            .args(args)
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .env("HOME", self.path("home"))
            .env("SHELL", "/bin/sh")
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    fn tmux_has(&self, name: &str) -> bool {
        self.tmux(&["has-session", "-t", &format!("={name}")])
            .status
            .success()
    }

    fn pane_format(&self, name: &str, fmt: &str) -> String {
        let o = self.tmux(&["display-message", "-p", "-t", &format!("={name}:"), fmt]);
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    fn server_pid(&self) -> Option<u32> {
        let o = self.tmux(&["display-message", "-p", "#{pid}"]);
        String::from_utf8_lossy(&o.stdout).trim().parse().ok()
    }

    fn server_start(&self) -> Option<i64> {
        let o = self.tmux(&["display-message", "-p", "#{start_time}"]);
        String::from_utf8_lossy(&o.stdout).trim().parse().ok()
    }

    fn kill_server_hard(&self) {
        let pid = self.server_pid().expect("a server to kill");
        assert!(
            Command::new("kill")
                .args(["-9", &pid.to_string()])
                .status()
                .unwrap()
                .success()
        );
        self.wait_gone(pid);
    }

    /// `kill-server`, then wait until the old server process is really gone
    /// (`kill-server` returns while the server is still shutting down, and a
    /// client that connects meanwhile gets "server exited unexpectedly").
    fn kill_server(&self) {
        let pid = self.server_pid().expect("a server to kill");
        assert!(self.tmux(&["kill-server"]).status.success());
        self.wait_gone(pid);
    }

    fn wait_gone(&self, pid: u32) {
        self.wait_until("the server process to exit", secs(10), || {
            !Path::new(&format!("/proc/{pid}")).exists() && self.server_pid().is_none()
        });
    }

    fn add(&self, title: &str, tool: &str, extra: &[&str]) -> String {
        let w = self.w();
        let mut args = vec!["add", w.as_str(), "-t", title, "-c", tool];
        args.extend_from_slice(extra);
        self.json(&args)["id"].as_str().unwrap().to_string()
    }

    fn start(&self, title: &str) {
        self.run(&["session", "start", title]);
    }

    fn show(&self, title: &str) -> Value {
        self.json(&["session", "show", title])
    }

    fn tmux_name(&self, title: &str) -> String {
        self.show(title)["tmux_session"]
            .as_str()
            .unwrap()
            .to_string()
    }

    fn deaths(&self, title: &str) -> Vec<Value> {
        self.show(title)["deaths"].as_array().unwrap().clone()
    }

    fn wait_until(&self, what: &str, timeout: Duration, mut f: impl FnMut() -> bool) {
        let deadline = Instant::now() + timeout;
        while !f() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Poll status passes until `title` has `n` death records; the newest.
    fn wait_death(&self, title: &str, n: usize) -> Value {
        let deadline = Instant::now() + secs(40);
        loop {
            self.run(&["list"]);
            let d = self.deaths(title);
            if d.len() >= n {
                return d[0].clone();
            }
            assert!(
                Instant::now() < deadline,
                "no death #{n} for {title}: {:#}",
                self.show(title)
            );
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    fn wait_status(&self, title: &str, status: &str, timeout: Duration) -> Value {
        let deadline = Instant::now() + timeout;
        let mut last = Value::Null;
        while Instant::now() < deadline {
            let list = self.json(&["list", "--all"]);
            if let Some(s) = list
                .as_array()
                .unwrap()
                .iter()
                .find(|s| s["title"] == title)
            {
                if s["status"] == status {
                    return s.clone();
                }
                last = s.clone();
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("{title} did not reach {status} within {timeout:?}; last: {last:#}");
    }

    /// The pid of the session's live pane (waits until there is one).
    fn pane_pid(&self, title: &str) -> u32 {
        let name = self.tmux_name(title);
        let deadline = Instant::now() + secs(10);
        loop {
            if self.pane_format(&name, "#{pane_dead}") == "0" {
                if let Ok(p) = self.pane_format(&name, "#{pane_pid}").parse() {
                    return p;
                }
            }
            assert!(Instant::now() < deadline, "no live pane for {title}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Wait until the session's program exited (the dead pane is kept),
    /// without running a status pass.
    fn wait_pane_dead(&self, title: &str) {
        let name = self.tmux_name(title);
        self.wait_until(&format!("the pane of {title} to die"), secs(10), || {
            self.pane_format(&name, "#{pane_dead}") == "1"
        });
    }

    fn signal(&self, title: &str, sig: &str) {
        let pid = self.pane_pid(title);
        assert!(
            Command::new("kill")
                .args(["-s", sig, &pid.to_string()])
                .status()
                .unwrap()
                .success(),
            "kill -s {sig} {pid}"
        );
    }

    fn db(&self) -> Db {
        Db::open(&self.data_dir().join("agent-swarm.db")).unwrap()
    }

    fn sql(&self, q: &str) {
        self.db().conn().execute_batch(q).unwrap();
    }

    /// A context on this env's store and socket, built without reading the
    /// process environment.
    fn ctx(&self) -> Context {
        let mut config = Config::default();
        config.tmux.socket_name = self.socket.clone();
        config.tmux.load_user_config = false;
        Context {
            paths: Paths {
                config_dir: self.path("config"),
                data_dir: self.data_dir(),
                cache_dir: self.path("cache"),
                runtime_dir: self.path("run"),
            },
            config,
            db: self.db(),
            tmux: Tmux::new("tmux", &self.socket, secs(10)),
            exe: PathBuf::from(BIN),
        }
    }

    fn fake_args(&self, session_id: &str) -> Vec<String> {
        let p = self.data_dir().join(format!("fake-args-{session_id}"));
        std::fs::read_to_string(&p)
            .unwrap_or_else(|e| panic!("reading {}: {e}", p.display()))
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn count_in_output(&self, title: &str, needle: &str) -> usize {
        let o = self.output(&["session", "output", title, "-n", "500"]);
        String::from_utf8_lossy(&o.stdout).matches(needle).count()
    }

    fn titles(v: &Value) -> Vec<String> {
        v["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["title"].as_str().unwrap().to_string())
            .collect()
    }

    fn outcomes(v: &Value) -> Vec<String> {
        v["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["outcome"].as_str().unwrap().to_string())
            .collect()
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = self.tmux(&["kill-server"]);
        let _ = std::fs::remove_file(socket_file(&self.socket));
    }
}

/// Everything a dry command must not change, read in-process.
#[derive(Debug, PartialEq)]
struct StoreState {
    sessions: Vec<Session>,
    deaths: i64,
    inbox: i64,
    events: i64,
}

fn store_state(env: &Env) -> StoreState {
    let db = env.db();
    StoreState {
        sessions: db.list_sessions(true).unwrap(),
        deaths: count(&db, "SELECT COUNT(*) FROM session_deaths"),
        inbox: count(&db, "SELECT COUNT(*) FROM inbox"),
        events: count(&db, "SELECT COUNT(*) FROM events"),
    }
}

// ===========================================================================
// End to end: how launches end
// ===========================================================================

const SIGNALS: [(&str, i64, &str); 5] = [
    ("TERM", 15, "SIGTERM"),
    ("KILL", 9, "SIGKILL"),
    ("HUP", 1, "SIGHUP"),
    ("INT", 2, "SIGINT"),
    ("USR1", 10, "SIGUSR1"),
];
const EXIT_CODES: [i64; 5] = [1, 2, 42, 126, 255];

#[test]
fn every_way_a_pane_can_end_is_recorded_once_with_its_cause() {
    let mut extra = String::from("[tools.sleeper]\ncommand = \"/bin/sleep\"\nargs = [\"600\"]\n");
    for n in EXIT_CODES {
        extra.push_str(&format!(
            "[tools.exit{n}]\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"echo out-{n}; exit {n}\"]\n"
        ));
    }
    extra.push_str(
        "[tools.clean]\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"echo out-clean; exit 0\"]\n",
    );
    let env = Env::with_config(&extra);
    let boss = env.add("boss", "claude", &[]);
    let mut kids: Vec<(String, String)> = Vec::new();
    for (sig, _, _) in SIGNALS {
        let t = format!("sig-{sig}");
        kids.push((t.clone(), env.add(&t, "sleeper", &["--parent", "boss"])));
        env.start(&t);
    }
    for n in EXIT_CODES {
        let t = format!("exit-{n}");
        kids.push((
            t.clone(),
            env.add(&t, &format!("exit{n}"), &["--parent", "boss"]),
        ));
        env.start(&t);
    }
    kids.push((
        "clean".into(),
        env.add("clean", "clean", &["--parent", "boss"]),
    ));
    env.start("clean");
    for (sig, _, _) in SIGNALS {
        env.signal(&format!("sig-{sig}"), sig);
    }

    for (sig, num, name) in SIGNALS {
        let t = format!("sig-{sig}");
        let d = env.wait_death(&t, 1);
        assert_eq!(d["cause"], "signal", "{t}: {d:#}");
        assert_eq!(d["exit_signal"], num, "{d:#}");
        assert!(d["exit_status"].is_null(), "{d:#}");
        assert!(d["died_at"].is_i64() && d["uptime_ms"].is_i64(), "{d:#}");
        let s = env.show(&t);
        assert_eq!(s["status"], "error");
        let detail = s["status_detail"].as_str().unwrap();
        assert!(detail.starts_with(&format!("killed by {name}")), "{detail}");
        assert_eq!(detail.contains("OOM"), num == 9, "{detail}");
        assert_eq!(s["desired_running"], true, "a signal keeps it wanted");
    }
    for n in EXIT_CODES {
        let t = format!("exit-{n}");
        let d = env.wait_death(&t, 1);
        assert_eq!(d["cause"], "exit_code", "{d:#}");
        assert_eq!(d["exit_status"], n);
        assert_eq!(d["fast"], true);
        // (tails: see a_death_tail_is_kept_whatever_the_pane_id)
        let s = env.show(&t);
        assert_eq!(s["status"], "error");
        assert_eq!(
            s["status_detail"],
            format!("process exited with status {n}")
        );
        assert_eq!(s["desired_running"], true);
    }
    let d = env.wait_death("clean", 1);
    assert_eq!(d["cause"], "clean_exit");
    assert_eq!(env.show("clean")["status"], "stopped");
    assert_eq!(
        env.show("clean")["desired_running"],
        false,
        "a clean exit is not wanted any more"
    );

    // the REASON column names each end
    let list = env.json(&["list"]);
    let reason = |t: &str| -> String {
        list.as_array()
            .unwrap()
            .iter()
            .find(|s| s["title"] == t)
            .unwrap()["reason"]
            .as_str()
            .unwrap()
            .to_string()
    };
    for (sig, _, name) in SIGNALS {
        assert!(reason(&format!("sig-{sig}")).starts_with(name), "{list:#}");
    }
    for n in EXIT_CODES {
        assert_eq!(reason(&format!("exit-{n}")), format!("exit {n}, fast"));
    }
    assert_eq!(reason("clean"), "clean exit, fast");

    // every dead pane was reaped; more passes record nothing more
    for (t, _) in &kids {
        assert!(!env.tmux_has(&env.tmux_name(t)), "{t} not reaped");
    }
    for _ in 0..3 {
        env.run(&["list"]);
        env.run(&["status"]);
    }
    for (t, _) in &kids {
        assert_eq!(env.deaths(t).len(), 1, "{t}");
    }
    // the parent heard about each end exactly once
    let items = env.json(&["inbox", "peek", &boss]);
    let items = items.as_array().unwrap();
    assert_eq!(items.len(), kids.len(), "{items:#?}");
    for (t, id) in &kids {
        let mine: Vec<&Value> = items
            .iter()
            .filter(|i| i["from_session_id"] == id.as_str())
            .collect();
        assert_eq!(mine.len(), 1, "{t}: {items:#?}");
        let kind = if t == "clean" { "stopped" } else { "error" };
        assert_eq!(mine[0]["kind"], kind, "{t}");
        assert!(
            mine[0]["body"]
                .as_str()
                .unwrap()
                .contains(&format!("child {t} (")),
            "{t}"
        );
    }
    // ... and only the clean exit is not offered for recovery
    let dry = env.json(&["recover", "--dry-run"]);
    let titles = Env::titles(&dry);
    assert_eq!(titles.len(), kids.len() - 1, "{dry:#}");
    assert!(!titles.contains(&"clean".to_string()));
}

#[test]
fn a_server_killed_under_its_only_session_is_that_sessions_end() {
    let env = Env::new();
    env.add("solo", "shell", &[]);
    env.start("solo");
    env.wait_status("solo", "idle", secs(10));
    env.kill_server_hard();
    let d = env.wait_death("solo", 1);
    assert_eq!(d["cause"], "session_gone", "{d:#}");
    assert!(
        d["summary"].as_str().unwrap().contains("only session"),
        "{d:#}"
    );
    assert!(d["died_at"].is_null() && d["uptime_ms"].is_null() && d["tail"].is_null());
    let s = env.show("solo");
    assert_eq!(s["status"], "stopped");
    assert_eq!(s["status_detail"], "tmux session gone");
    assert_eq!(s["desired_running"], true);
    let dry = env.json(&["recover", "--dry-run"]);
    assert_eq!(Env::outcomes(&dry), vec!["would_restart"]);
    assert!(
        dry["items"][0]["previous_end"]
            .as_str()
            .unwrap()
            .contains("only session")
    );
}

#[test]
fn a_server_killed_under_several_sessions_is_server_gone_for_the_open_ones() {
    let env = Env::new();
    for t in ["a", "b", "c", "never"] {
        env.add(t, "shell", &[]);
    }
    for t in ["a", "b", "c"] {
        env.start(t);
    }
    for t in ["a", "b", "c"] {
        env.wait_status(t, "idle", secs(10));
    }
    env.run(&["session", "stop", "c"]);
    env.kill_server_hard();
    env.run(&["list"]);
    for t in ["a", "b"] {
        let d = env.wait_death(t, 1);
        assert_eq!(d["cause"], "server_gone", "{t}: {d:#}");
        assert!(
            d["summary"]
                .as_str()
                .unwrap()
                .starts_with("tmux server exited")
        );
        let s = env.show(t);
        assert_eq!(s["status_detail"], "tmux server exited");
        assert_eq!(s["desired_running"], true);
    }
    assert!(env.deaths("c").is_empty(), "a stop is not a death");
    assert_eq!(env.show("c")["status_detail"], "stopped by user");
    assert!(env.deaths("never").is_empty());
    assert_eq!(env.show("never")["status_detail"], "created");
    let dry = env.json(&["recover", "--dry-run"]);
    assert_eq!(Env::titles(&dry), vec!["a", "b"]);
}

#[test]
fn sessions_of_a_server_replaced_before_anyone_looked_are_server_gone() {
    let env = Env::new();
    for t in ["x", "y"] {
        env.add(t, "shell", &[]);
        env.start(t);
    }
    env.wait_status("y", "idle", secs(10));
    let old = env.server_start().unwrap();
    env.kill_server();
    // tmux start times have one-second resolution: start the new server in
    // a later second so it is distinguishable
    env.wait_until("the next second", secs(5), || unix_now_s() > old);
    let o = env.tmux(&["new-session", "-d", "-s", "foreign", "sleep 600"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(env.server_start().unwrap() > old);
    env.run(&["list"]);
    for t in ["x", "y"] {
        assert_eq!(env.deaths(t)[0]["cause"], "server_gone", "{t}");
    }
    assert!(
        env.tmux_has("foreign"),
        "a session that is not ours is left alone"
    );
}

#[test]
fn a_changed_boot_id_is_recorded_as_a_reboot_and_offered_for_recovery() {
    let env = Env::new();
    for t in ["r1", "r2", "r3"] {
        env.add(t, "shell", &[]);
        env.start(t);
    }
    for t in ["r1", "r2", "r3"] {
        env.wait_status(t, "idle", secs(10));
    }
    // as if r1 and r2 had been launched in another boot
    env.sql(&format!(
        "UPDATE sessions SET launch_boot_id = '{OTHER_BOOT}' WHERE title IN ('r1', 'r2')"
    ));
    // while their panes live, the boot id means nothing
    env.run(&["list"]);
    assert!(env.deaths("r1").is_empty());
    env.kill_server();
    env.run(&["list"]);
    for t in ["r1", "r2"] {
        let d = &env.deaths(t)[0];
        assert_eq!(d["cause"], "host_rebooted", "{t}: {d:#}");
        let s = env.show(t);
        assert_eq!(s["status"], "stopped");
        assert_eq!(s["status_detail"], "host rebooted");
        assert_eq!(s["desired_running"], true);
    }
    assert_eq!(env.deaths("r3")[0]["cause"], "server_gone");
    // the TUI banner says it was a server exit / reboot
    let ctx = env.ctx();
    let report: PassReport = ctx.status_pass_dry().unwrap();
    let sum = recover::summary(&ctx, &report, None).unwrap();
    assert_eq!(sum.count, 3);
    assert!(sum.after_server_exit);
    let dry = env.json(&["recover", "--dry-run"]);
    let r1 = dry["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["title"] == "r1")
        .unwrap();
    assert!(
        r1["previous_end"]
            .as_str()
            .unwrap()
            .starts_with("host rebooted"),
        "{dry:#}"
    );
    let (ok, done) = env.json_status(&["recover", "--yes", "--spacing", "0", "--verify", "0s"]);
    assert!(ok, "{done:#}");
    assert_eq!(Env::outcomes(&done), vec!["up", "up", "up"]);
}

#[test]
fn the_fast_flag_on_real_panes_around_fifteen_seconds() {
    let env = Env::with_config(
        "[tools.d13]\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"sleep 13; echo bye13; exit 1\"]\n\
         [tools.d17]\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"sleep 17; echo bye17; exit 1\"]\n\
         [tools.sleeper]\ncommand = \"/bin/sleep\"\nargs = [\"600\"]\n",
    );
    env.add("d13", "d13", &[]);
    env.add("d17", "d17", &[]);
    env.add("vanish", "sleeper", &[]);
    for t in ["d13", "d17", "vanish"] {
        env.start(t);
    }
    // a session killed right after its start: no exact death time, but
    // noticed within 15 s of the start, so fast
    let name = env.tmux_name("vanish");
    assert!(
        env.tmux(&["kill-session", "-t", &format!("={name}")])
            .status
            .success()
    );
    let v = env.wait_death("vanish", 1);
    assert_eq!(v["cause"], "session_gone");
    assert_eq!(v["fast"], true, "{v:#}");
    assert!(
        v["summary"]
            .as_str()
            .unwrap()
            .contains("of the start (fast)"),
        "{v:#}"
    );

    let d = env.wait_death("d13", 1);
    let up = d["uptime_ms"].as_i64().unwrap();
    assert!((12_000..15_000).contains(&up), "{d:#}");
    assert_eq!(d["fast"], true, "{d:#}");
    assert!(d["summary"].as_str().unwrap().ends_with("(fast)"));
    let d = env.wait_death("d17", 1);
    let up = d["uptime_ms"].as_i64().unwrap();
    assert!((16_000..19_000).contains(&up), "{d:#}");
    assert_eq!(d["fast"], false, "{d:#}");
    assert!(!d["summary"].as_str().unwrap().contains("fast"));
    assert!(d["tail"].as_str().unwrap().contains("bye17"));
}

#[test]
fn death_tails_have_no_escapes_keep_long_lines_and_drop_the_banner() {
    let env = Env::with_config(
        "[tools.ansi]\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"printf '\\\\033[1;31mRED-ALERT\\\\033[0m plain\\\\n'; \
         printf '\\\\033[38;5;82mGREEN\\\\033[0m\\\\n'; echo 'wide: ünïcödé ✓ 漢字'; \
         head -c 5000 /dev/zero | tr '\\\\0' L; echo; echo END-MARK; exit 1\"]\n\
         [tools.many]\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"i=1; while [ $i -le 100 ]; do echo line-$i; i=$((i+1)); done; exit 1\"]\n\
         [tools.silent]\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"exit 2\"]\n",
    );
    for t in ["ansi", "many", "silent"] {
        env.add(t, t, &[]);
        env.start(t);
    }
    let d = env.wait_death("ansi", 1);
    let tail = d["tail"].as_str().unwrap();
    assert!(
        !tail.contains('\u{1b}'),
        "escape sequences in the tail: {tail:?}"
    );
    assert!(
        tail.contains("RED-ALERT plain") && tail.contains("GREEN"),
        "{tail}"
    );
    assert!(tail.contains("wide: ünïcödé ✓ 漢字"), "{tail}");
    assert!(
        tail.lines()
            .any(|l| l.len() == 5_000 && l.chars().all(|c| c == 'L')),
        "the 5000-character line is not kept whole"
    );
    assert_eq!(tail.lines().last(), Some("END-MARK"), "{tail}");
    assert!(!tail.contains("[agent-swarm] pane exited"), "{tail}");
    // `session output` of the ended session serves the recorded lines
    let o = env.output(&["session", "output", "ansi", "-n", "1"]);
    assert_eq!(String::from_utf8_lossy(&o.stdout).trim(), "END-MARK");

    let d = env.wait_death("many", 1);
    let tail = d["tail"].as_str().unwrap();
    let lines: Vec<&str> = tail.lines().collect();
    assert_eq!(lines.len(), death::TAIL_LINES, "{tail}");
    assert_eq!((lines[0], lines[39]), ("line-61", "line-100"));

    // nothing printed: no tail to show, and `session output` says so
    let d = env.wait_death("silent", 1);
    assert!(
        d["tail"].as_str().is_none_or(|t| t.trim().is_empty()),
        "{d:#}"
    );
    let o = env.output(&["session", "output", "silent"]);
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("not running"));
}

/// tmux numbers panes `%0`, `%1`, ... for the server's whole life, so on a
/// server that has made a few panes every pane id is `%4` or more.
#[test]
fn a_death_tail_is_kept_whatever_the_pane_id() {
    let env = Env::with_config(
        "[tools.sleeper]\ncommand = \"/bin/sleep\"\nargs = [\"600\"]\n\
         [tools.talk]\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"echo last-words; exit 3\"]\n",
    );
    // panes %0 .. %4 on this server
    for i in 0..5 {
        env.add(&format!("pad{i}"), "sleeper", &[]);
        env.start(&format!("pad{i}"));
    }
    env.add("talk", "talk", &[]);
    env.start("talk");
    env.wait_pane_dead("talk");
    let pane = env.pane_format(&env.tmux_name("talk"), "#{pane_id}");
    assert_eq!(pane, "%5");
    let d = env.wait_death("talk", 1);
    assert_eq!(d["exit_status"], 3);
    assert!(
        d["tail"].as_str().is_some_and(|t| t.contains("last-words")),
        "the last lines of pane {pane} were lost: {d:#}"
    );
    let o = env.output(&["session", "output", "talk"]);
    assert!(String::from_utf8_lossy(&o.stdout).contains("last-words"));
}

#[test]
fn a_death_tail_keeps_the_last_forty_lines_even_with_long_lines() {
    let env = Env::with_config(
        "[tools.longmix]\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"i=1; while [ $i -le 60 ]; do echo line-$i; i=$((i+1)); done; \
         head -c 6000 /dev/zero | tr '\\\\0' A; echo; head -c 6000 /dev/zero | tr '\\\\0' B; echo; echo LAST; exit 1\"]\n",
    );
    env.add("longmix", "longmix", &[]);
    env.start("longmix");
    let d = env.wait_death("longmix", 1);
    let tail = d["tail"].as_str().unwrap();
    let lines: Vec<&str> = tail.lines().collect();
    // README: "tail | the last 40 lines of the pane" = line-24 .. line-60,
    // the two long lines and LAST
    assert_eq!(
        lines.len(),
        40,
        "{:?}",
        lines
            .iter()
            .map(|l| &l[..l.len().min(10)])
            .collect::<Vec<_>>()
    );
    assert_eq!(lines[0], "line-24");
}

#[test]
fn death_history_keeps_the_last_twenty_launches_per_session() {
    let env = Env::with_config(
        "[tools.quick]\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"echo quick; exit 1\"]\n",
    );
    env.add("anchor", "shell", &[]);
    env.start("anchor"); // keeps one server up through all launches
    let q = env.add("q", "quick", &[]);
    let other = env.add("other", "quick", &[]);
    for _ in 0..3 {
        env.start("other");
        env.wait_pane_dead("other");
    }
    for _ in 0..23 {
        // each start records how the previous launch ended first
        env.start("q");
        env.wait_pane_dead("q");
    }
    env.run(&["list"]);
    let db = env.db();
    let all = db.deaths_for(&q, 100).unwrap();
    assert_eq!(all.len() as i64, death::KEEP_PER_SESSION);
    let gens: Vec<i64> = all.iter().map(|d| d.launch_gen).collect();
    assert_eq!(
        gens,
        (4..=23).rev().collect::<Vec<i64>>(),
        "the newest 20, newest first"
    );
    assert!(all.iter().all(|d| d.fast && d.cause == Cause::ExitCode));
    assert_eq!(
        db.deaths_for(&other, 100).unwrap().len(),
        3,
        "pruning is per session"
    );
    assert_eq!(count(&db, "SELECT COUNT(*) FROM session_deaths"), 23);
    assert_eq!(
        env.deaths("q").len(),
        5,
        "`session show` lists the newest five"
    );
    // the chain of fast deaths makes recover leave it alone
    let dry = env.json(&["recover", "--dry-run"]);
    let it = dry["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["title"] == "q")
        .unwrap()
        .clone();
    assert_eq!(it["outcome"], "skipped", "{dry:#}");
}

// ===========================================================================
// End to end: the session lifecycle
// ===========================================================================

#[test]
fn starting_a_live_session_again_is_refused_and_changes_nothing() {
    let env = Env::new();
    env.add("a", "shell", &[]);
    env.start("a");
    env.wait_status("a", "idle", secs(10));
    let before = env.show("a");
    let err = env.run_fail(&["session", "start", "a"]);
    assert!(err.contains("already running"), "{err}");
    let after = env.show("a");
    assert_eq!(after["launch_gen"], before["launch_gen"]);
    assert_eq!(after["status"], "idle");
    assert!(after["deaths"].as_array().unwrap().is_empty());
    assert!(env.tmux_has(&env.tmux_name("a")));
}

#[test]
fn stop_closes_the_launch_without_a_death_and_is_idempotent() {
    let env = Env::new();
    let a = env.add("a", "shell", &[]);
    let never = env.add("never", "shell", &[]);
    env.start("a");
    env.wait_status("a", "idle", secs(10));
    env.run(&["session", "stop", "a"]);
    let s = env.show("a");
    assert_eq!(s["status"], "stopped");
    assert_eq!(s["status_source"], "user");
    assert_eq!(s["status_detail"], "stopped by user");
    assert_eq!(s["desired_running"], false);
    assert_eq!(s["ended_gen"], s["launch_gen"]);
    let db = env.db();
    assert_eq!(db.count_events(&a, "status:stopped").unwrap(), 1);
    env.run(&["session", "stop", "a"]);
    env.run(&["session", "stop", "never"]);
    for _ in 0..3 {
        env.run(&["list"]);
    }
    assert_eq!(
        db.count_events(&a, "status:stopped").unwrap(),
        1,
        "a second stop is a no-op"
    );
    assert_eq!(db.count_events(&never, "status:stopped").unwrap(), 0);
    assert_eq!(env.show("never")["status_detail"], "created");
    assert!(env.deaths("a").is_empty());
    assert!(
        env.json(&["recover", "--dry-run"])["items"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn stopping_a_session_whose_program_already_exited_keeps_how_it_ended() {
    let env = Env::with_config(
        "[tools.exit5]\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"echo bye5; exit 5\"]\n",
    );
    env.add("a", "exit5", &[]);
    env.start("a");
    env.wait_pane_dead("a"); // no status pass has seen it yet
    env.run(&["session", "stop", "a"]);
    let s = env.show("a");
    let d = &s["deaths"][0];
    assert_eq!(d["cause"], "exit_code", "{s:#}");
    assert_eq!(d["exit_status"], 5);
    assert!(d["tail"].as_str().unwrap().contains("bye5"));
    assert_eq!(s["status_detail"], "stopped by user");
    assert_eq!(s["desired_running"], false);
    assert!(!env.tmux_has(&env.tmux_name("a")));
    let list = env.json(&["list"]);
    assert_eq!(list[0]["reason"], "exit 5, fast");
    assert!(
        env.json(&["recover", "--dry-run"])["items"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn archiving_a_session_whose_program_already_exited_records_and_reaps_it() {
    let env = Env::with_config(
        "[tools.exit5]\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"echo bye5; exit 5\"]\n",
    );
    env.add("a", "exit5", &[]);
    env.start("a");
    env.wait_pane_dead("a");
    // not running any more, so no --stop is needed
    env.run(&["session", "archive", "a"]);
    for _ in 0..3 {
        env.run(&["list", "--all"]);
    }
    let s = env.show("a");
    assert_ne!(
        s["status"], "starting",
        "an archived dead session shown as live: {s:#}"
    );
    assert_eq!(s["deaths"].as_array().unwrap().len(), 1, "{s:#}");
    assert!(
        !env.tmux_has(&env.tmux_name("a")),
        "the dead pane lingers on the server"
    );
}

#[test]
fn a_launch_whose_db_update_was_lost_is_adopted_after_the_grace_and_ends_once() {
    let env = Env::new();
    let id = env.add("a", "shell", &[]);
    env.start("a");
    env.wait_status("a", "idle", secs(10));
    // as if the process crashed between tmux new-session and the DB write
    let now = agent_swarm::core::util::now_ms();
    env.sql(&format!(
        "UPDATE sessions SET status = 'stopped', status_source = 'system', status_detail = 'created', \
         ended_gen = launch_gen, status_updated_at = {now} WHERE id = '{id}'"
    ));
    env.run(&["list"]);
    assert_eq!(env.show("a")["status"], "stopped", "within the grace");
    env.sql(&format!(
        "UPDATE sessions SET status_updated_at = {} WHERE id = '{id}'",
        now - 6_000
    ));
    env.run(&["list"]);
    let s = env.show("a");
    assert_eq!(s["status"], "idle", "{s:#}");
    assert_eq!(s["status_detail"], "adopted live tmux session");
    assert_eq!(
        s["ended_gen"].as_i64().unwrap(),
        s["launch_gen"].as_i64().unwrap() - 1
    );
    env.run(&["session", "send", "a", "exit 6"]);
    let d = env.wait_death("a", 1);
    assert_eq!(d["exit_status"], 6);
    assert_eq!(d["launch_gen"], s["launch_gen"]);
    for _ in 0..3 {
        env.run(&["list"]);
    }
    assert_eq!(env.deaths("a").len(), 1);
}

#[test]
fn a_pass_records_each_end_once_and_its_report_matches_the_database() {
    let env = Env::with_config(
        "[tools.exit4]\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"echo four; exit 4\"]\n\
         [tools.sleeper]\ncommand = \"/bin/sleep\"\nargs = [\"600\"]\n",
    );
    env.add("idle", "shell", &[]);
    env.add("dies", "exit4", &[]);
    env.add("gone", "shell", &[]);
    env.add("busy", "sleeper", &[]);
    // `dies` last: every `session start` runs a pass that would record it
    for t in ["idle", "gone", "busy", "dies"] {
        env.start(t);
    }
    env.wait_pane_dead("dies");
    let gone = env.tmux_name("gone");
    env.pane_pid("gone");
    assert!(
        env.tmux(&["kill-session", "-t", &format!("={gone}")])
            .status
            .success()
    );

    let db = env.db();
    let tmux = Tmux::new("tmux", &env.socket, secs(10));
    let engine = StatusEngine::new(&db, &tmux, ReconcileOptions::default());
    let r1 = engine.pass().unwrap();
    assert!(r1.tmux_error.is_none());
    assert_eq!(r1.sessions, db.list_sessions(true).unwrap());
    let ends: Vec<(&str, Cause, bool)> = r1
        .deaths()
        .map(|(c, d)| (c.title.as_str(), d.verdict.cause, d.tail.is_some()))
        .collect();
    assert_eq!(ends.len(), 2, "{ends:?}");
    assert!(ends.contains(&("dies", Cause::ExitCode, true)), "{ends:?}");
    assert!(
        ends.contains(&("gone", Cause::SessionGone, false)),
        "{ends:?}"
    );
    assert!(
        !env.tmux_has(&env.tmux_name("dies")),
        "reaped after recording"
    );
    // the same world again: no end is recorded twice, nothing goes terminal
    for _ in 0..2 {
        let r = engine.pass().unwrap();
        assert_eq!(r.sessions, db.list_sessions(true).unwrap());
        assert!(
            r.changes.iter().all(|c| c.death.is_none()),
            "{:?}",
            r.changes
        );
        assert!(
            r.changes.iter().all(|c| c.to.is_none_or(|t| t.is_live())),
            "{:?}",
            r.changes
        );
        let dry = engine.dry_pass().unwrap();
        assert!(dry.changes.iter().all(|c| c.death.is_none()));
    }
    assert_eq!(count(&db, "SELECT COUNT(*) FROM session_deaths"), 2);
}

#[test]
fn a_vanished_working_directory_fails_start_and_recover_without_a_launch() {
    let env = Env::new();
    let sub = env.work.join("sub");
    std::fs::create_dir(&sub).unwrap();
    env.run(&["add", &sub.to_string_lossy(), "-t", "lost"]);
    env.start("lost");
    env.wait_status("lost", "idle", secs(10));
    env.kill_server();
    env.run(&["list"]);
    std::fs::remove_dir(&sub).unwrap();
    for _ in 0..2 {
        // one attempt per run, a fresh attempt on the next run
        let (ok, r) = env.json_status(&["recover", "--yes", "--spacing", "0"]);
        assert!(!ok, "a failed restart exits 1: {r:#}");
        assert_eq!(Env::outcomes(&r), vec!["failed"]);
        assert!(
            r["items"][0]["detail"]
                .as_str()
                .unwrap()
                .contains("no longer exists"),
            "{r:#}"
        );
        let s = env.show("lost");
        assert_eq!(s["status"], "error");
        assert_eq!(s["launch_gen"], 1, "no launch was made");
        assert_eq!(
            s["deaths"].as_array().unwrap().len(),
            1,
            "a refused start is not a death"
        );
        assert!(env.server_pid().is_none());
    }
}

#[test]
fn launch_failures_are_fast_deaths_and_recover_gives_up_after_two() {
    let env = Env::new();
    env.set_launch_as("scope");
    env.add("lf", "shell", &[]);
    // no user manager reachable: a "scope" launch cannot be made
    let run = |args: &[&str]| {
        env.cmd()
            .env_remove("XDG_RUNTIME_DIR")
            .args(args)
            .output()
            .unwrap()
    };
    let o = run(&["session", "start", "lf"]);
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("systemd-run --user is not usable"));
    let s = env.show("lf");
    assert_eq!(s["status"], "error");
    assert!(
        s["status_detail"]
            .as_str()
            .unwrap()
            .starts_with("launch failed: "),
        "{s:#}"
    );
    assert_eq!(s["desired_running"], true);
    let d = &s["deaths"][0];
    assert_eq!(d["cause"], "launch_failed");
    assert_eq!(
        (d["fast"].clone(), d["uptime_ms"].clone()),
        (Value::Bool(true), Value::from(0))
    );
    assert_eq!(env.json(&["list"])[0]["reason"], "launch failed");

    let o = run(&["--json", "recover", "--yes", "--spacing", "0"]);
    assert!(!o.status.success());
    let r: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(Env::outcomes(&r), vec!["failed"], "{r:#}");
    assert_eq!(env.deaths("lf").len(), 2);
    let o = run(&["--json", "recover", "--yes", "--spacing", "0"]);
    assert!(o.status.success(), "only skipped: success");
    let r: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(Env::outcomes(&r), vec!["skipped"], "{r:#}");
    assert_eq!(env.show("lf")["launch_gen"], 2);
    assert!(
        env.server_pid().is_none(),
        "no tmux server was ever started"
    );
}

// ===========================================================================
// End to end: recover
// ===========================================================================

/// Kill the server under every listed (already started) session and let a
/// pass record it.
fn crash_all(env: &Env, titles: &[&str]) {
    for t in titles {
        env.wait_status(t, "idle", secs(10));
    }
    env.kill_server();
    env.run(&["list"]);
}

#[test]
fn recover_goes_ungrouped_first_then_by_group_and_creation_and_limit_takes_the_head() {
    let env = Env::new();
    let plan: [(&str, Option<&str>, i64); 5] = [
        ("u-late", None, 50),
        ("z-1", Some("zeta"), 10),
        ("a-2", Some("alpha"), 40),
        ("u-early", None, 20),
        ("a-1", Some("alpha"), 30),
    ];
    for (t, g, at) in plan {
        match g {
            Some(g) => env.add(t, "shell", &["-g", g]),
            None => env.add(t, "shell", &[]),
        };
        env.sql(&format!(
            "UPDATE sessions SET created_at = {at} WHERE title = '{t}'"
        ));
        env.start(t);
    }
    crash_all(&env, &plan.map(|p| p.0));
    let order = ["u-early", "u-late", "a-1", "a-2", "z-1"];
    assert_eq!(Env::titles(&env.json(&["recover", "--dry-run"])), order);
    assert_eq!(
        Env::titles(&env.json(&["recover", "--dry-run", "-g", "alpha"])),
        vec!["a-1", "a-2"]
    );
    let (ok, r) = env.json_status(&[
        "recover",
        "--yes",
        "--spacing",
        "0",
        "--verify",
        "0s",
        "--limit",
        "2",
    ]);
    assert!(ok, "{r:#}");
    assert_eq!(Env::titles(&r), order);
    assert_eq!(
        Env::outcomes(&r),
        vec![
            "up",
            "up",
            "not_attempted",
            "not_attempted",
            "not_attempted"
        ]
    );
    for (t, up) in [
        ("u-early", true),
        ("u-late", true),
        ("a-1", false),
        ("z-1", false),
    ] {
        assert_eq!(env.tmux_has(&env.tmux_name(t)), up, "{t}");
    }
    let (ok, r) = env.json_status(&["recover", "--yes", "--spacing", "0", "--verify", "0s"]);
    assert!(ok);
    assert_eq!(Env::titles(&r), vec!["a-1", "a-2", "z-1"]);
    assert_eq!(Env::outcomes(&r), vec!["up", "up", "up"]);
    let (ok, r) = env.json_status(&["recover", "--yes"]);
    assert!(ok);
    assert!(
        r["items"].as_array().unwrap().is_empty(),
        "nothing is started twice"
    );
    for t in order {
        assert_eq!(env.show(t)["launch_gen"], 2, "{t}");
    }
}

/// `recover` with several `-g`, with `""` (the ungrouped sessions) and
/// with names that differ only by spaces, in the library (`candidates`,
/// the single group of before; `candidates_in`, the list) and on the
/// command line: each picks exactly the sessions of the groups named.
#[test]
fn recover_candidates_of_several_groups_and_of_the_ungrouped_ones() {
    let env = Env::new();
    let plan: [(&str, Option<&str>); 4] = [
        ("u", None),
        ("a", Some("alpha")),
        ("z", Some("zeta")),
        ("b", Some("beta")),
    ];
    for (t, g) in plan {
        match g {
            Some(g) => env.add(t, "shell", &["-g", g]),
            None => env.add(t, "shell", &[]),
        };
        env.start(t);
    }
    crash_all(&env, &plan.map(|p| p.0));
    let ctx = env.ctx();
    let titles = |c: Vec<recover::Candidate>| -> Vec<String> {
        let mut t: Vec<String> = c.into_iter().map(|c| c.session.title).collect();
        t.sort();
        t
    };
    let one = |g: Option<&str>| titles(recover::candidates(&ctx, g, true).unwrap());
    let any = |gs: &[&str]| {
        let gs: Vec<String> = gs.iter().map(|g| g.to_string()).collect();
        titles(recover::candidates_in(&ctx, &gs, true).unwrap())
    };
    assert_eq!(one(None), ["a", "b", "u", "z"]);
    assert_eq!(one(Some("alpha")), ["a"]);
    assert!(one(Some("nope")).is_empty());
    assert_eq!(any(&[]), one(None));
    assert_eq!(any(&["alpha"]), one(Some("alpha")));
    assert_eq!(any(&[""]), ["u"]);
    assert_eq!(any(&["alpha", "", "zeta"]), ["a", "u", "z"]);
    assert_eq!(any(&[" alpha ", "alpha"]), ["a"]);
    assert!(any(&["nope"]).is_empty());
    let mut cli = Env::titles(&env.json(&["recover", "--dry-run", "-g", "beta", "-g", ""]));
    cli.sort();
    assert_eq!(cli, ["b", "u"]);
    // a dry look restarted nothing
    for (t, _) in plan {
        assert_eq!(env.show(t)["status"], "stopped", "{t}");
    }
}

#[test]
fn recover_spacing_paces_the_starts_and_bad_durations_are_rejected() {
    let env = Env::new();
    for t in ["s1", "s2", "s3"] {
        env.add(t, "shell", &[]);
        env.start(t);
    }
    crash_all(&env, &["s1", "s2", "s3"]);
    for bad in [
        "--spacing=2h",
        "--spacing=-1s",
        "--spacing=abc",
        "--spacing=1x",
    ] {
        let err = env.run_fail(&["recover", "--dry-run", bad]);
        assert!(err.contains("duration"), "{bad}: {err}");
    }
    let t = Instant::now();
    let (ok, r) = env.json_status(&["recover", "--yes", "--spacing", "700ms", "--verify", "0s"]);
    assert!(ok, "{r:#}");
    assert_eq!(Env::outcomes(&r), vec!["up", "up", "up"]);
    assert!(
        t.elapsed() >= Duration::from_millis(1_400),
        "{:?}",
        t.elapsed()
    );
}

#[test]
fn recover_with_nothing_to_do() {
    let env = Env::new();
    // no store at all yet
    let (ok, r) = env.json_status(&["recover", "--dry-run"]);
    assert!(ok);
    assert!(r["items"].as_array().unwrap().is_empty());
    assert_eq!(
        env.run(&["recover"]).trim(),
        "nothing to recover",
        "no --yes needed"
    );
    // only sessions that are not meant to run
    env.add("never", "shell", &[]);
    env.add("stopped", "shell", &[]);
    env.start("stopped");
    env.wait_status("stopped", "idle", secs(10));
    env.run(&["session", "stop", "stopped"]);
    let (ok, r) = env.json_status(&["recover", "--yes"]);
    assert!(ok);
    assert!(r["items"].as_array().unwrap().is_empty());
    assert_eq!(env.run(&["recover"]).trim(), "nothing to recover");
    assert_eq!(
        env.run(&["recover", "-g", "no-such-group"]).trim(),
        "nothing to recover"
    );
    // --limit 0 restarts nothing, and so needs no confirmation
    env.add("w", "shell", &[]);
    env.start("w");
    crash_all(&env, &["w"]);
    assert_eq!(
        env.run(&["recover", "--limit", "0"]).trim(),
        "nothing to recover"
    );
    let (ok, r) = env.json_status(&["recover", "--yes", "--limit", "0"]);
    assert!(ok);
    assert_eq!(Env::outcomes(&r), vec!["not_attempted"]);
    assert_eq!(env.show("w")["launch_gen"], 1);
}

#[test]
fn recover_dry_run_and_a_refused_recover_write_nothing_even_with_ends_pending() {
    let env = Env::new();
    for t in ["a", "b"] {
        env.add(t, "shell", &[]);
        env.start(t);
    }
    env.wait_status("a", "idle", secs(10));
    env.wait_status("b", "idle", secs(10));
    env.kill_server();
    // no pass has recorded the ends yet
    let before = store_state(&env);
    assert_eq!(before.deaths, 0);
    let dry = env.json(&["recover", "--dry-run"]);
    assert_eq!(Env::outcomes(&dry), vec!["would_restart", "would_restart"]);
    for i in dry["items"].as_array().unwrap() {
        assert!(
            i["previous_end"]
                .as_str()
                .unwrap()
                .starts_with("tmux server exited"),
            "{dry:#}"
        );
    }
    env.run(&["recover", "--dry-run", "--limit", "1", "-g", "nope"]);
    assert_eq!(store_state(&env), before, "a dry run wrote something");
    // without --yes and without a terminal: refused, nothing written or started
    let err = env.run_fail(&["recover"]);
    assert!(
        err.contains("--yes") && err.contains("2 session(s)"),
        "{err}"
    );
    let err = env.run_fail(&["recover", "--limit", "1"]);
    assert!(err.contains("1 session(s)"), "{err}");
    assert_eq!(
        store_state(&env),
        before,
        "a refused recover wrote something"
    );
    assert!(env.server_pid().is_none());
    // a real recover records the ends first, then restarts
    let (ok, r) = env.json_status(&["recover", "--yes", "--spacing", "0", "--verify", "0s"]);
    assert!(ok, "{r:#}");
    assert_eq!(env.deaths("a")[0]["cause"], "server_gone");
}

#[test]
fn recover_never_starts_archived_or_user_stopped_sessions() {
    let env = Env::new();
    for t in ["keep", "stopped", "archived"] {
        env.add(t, "shell", &[]);
        env.start(t);
    }
    for t in ["keep", "stopped", "archived"] {
        env.wait_status(t, "idle", secs(10));
    }
    env.run(&["session", "stop", "stopped"]);
    env.run(&["session", "archive", "archived", "--stop"]);
    // even a stale "meant to run" flag never makes an archived session a candidate
    env.sql("UPDATE sessions SET desired_running = 1 WHERE title = 'archived'");
    env.kill_server();
    env.run(&["list"]);
    assert_eq!(
        Env::titles(&env.json(&["recover", "--dry-run"])),
        vec!["keep"]
    );
    let (ok, r) = env.json_status(&["recover", "--yes", "--spacing", "0", "--verify", "0s"]);
    assert!(ok);
    assert_eq!(Env::titles(&r), vec!["keep"]);
    for (t, launches) in [("keep", 2), ("stopped", 1), ("archived", 1)] {
        assert_eq!(env.show(t)["launch_gen"], launches, "{t}");
    }
    assert!(!env.tmux_has(&env.tmux_name("archived")));
    assert!(!env.tmux_has(&env.tmux_name("stopped")));
}

#[test]
fn recover_tries_each_session_once_per_run_and_counts_only_consecutive_fast_deaths() {
    let env = Env::with_config(FLIP_TOOL);
    let die = env.path("die");
    std::fs::write(&die, "").unwrap();
    let id = env.add("flip", "flip", &[]);
    env.add("good", "shell", &[]);
    env.start("good");
    env.start("flip");
    let d = env.wait_death("flip", 1);
    assert_eq!(d["fast"], true);
    // pretend the first death was slow: one fast death is no reason to give up
    env.sql(&format!(
        "UPDATE session_deaths SET fast = 0 WHERE session_id = '{id}'"
    ));

    let (ok, r) = env.json_status(&["recover", "--yes", "--spacing", "0"]);
    assert!(!ok, "a restart that died exits 1");
    assert_eq!(
        Env::titles(&r),
        vec!["flip"],
        "the live session is no candidate"
    );
    assert_eq!(Env::outcomes(&r), vec!["died"]);
    assert!(
        !r["items"][0]["detail"].as_str().unwrap().contains("twice"),
        "{r:#}"
    );
    assert_eq!(env.show("flip")["launch_gen"], 2, "exactly one attempt");

    let (ok, r) = env.json_status(&["recover", "--yes", "--spacing", "0"]);
    assert!(!ok);
    assert_eq!(Env::outcomes(&r), vec!["died"]);
    assert!(
        r["items"][0]["detail"]
            .as_str()
            .unwrap()
            .contains("twice in a row"),
        "{r:#}"
    );
    assert_eq!(env.show("flip")["launch_gen"], 3);

    let (ok, r) = env.json_status(&["recover", "--yes", "--spacing", "0"]);
    assert!(ok, "only skipped: success");
    assert_eq!(Env::outcomes(&r), vec!["skipped"]);
    assert_eq!(env.show("flip")["launch_gen"], 3, "not started");

    // a launch the user stopped in between breaks the chain
    std::fs::remove_file(&die).unwrap();
    env.start("flip"); // gen 4 stays up
    env.pane_pid("flip");
    env.run(&["session", "stop", "flip"]);
    std::fs::write(&die, "").unwrap();
    env.start("flip"); // gen 5 dies fast
    env.wait_death("flip", 4);
    let dry = env.json(&["recover", "--dry-run"]);
    assert_eq!(Env::outcomes(&dry), vec!["would_restart"], "{dry:#}");
    let (ok, r) = env.json_status(&["recover", "--yes", "--spacing", "0"]);
    assert!(!ok);
    assert_eq!(Env::outcomes(&r), vec!["died"]);
    assert_eq!(env.show("flip")["launch_gen"], 6);
}

#[test]
fn recover_reports_a_claude_that_never_reports_in_without_failing() {
    let env = Env::build("", true);
    env.add("c", "claude", &[]);
    env.start("c");
    env.pane_pid("c");
    env.kill_server();
    // still `starting` (no hook ever came), but the start recorded the pane
    // tmux created: its end is recorded at once (the starting grace only
    // covers a start whose tmux session does not exist yet)
    env.run(&["list"]);
    let s = env.show("c");
    assert_eq!(
        (s["status"].clone(), s["desired_running"].clone()),
        (Value::from("stopped"), Value::Bool(true))
    );
    let (ok, r) = env.json_status(&["recover", "--yes", "--spacing", "0", "--verify", "2s"]);
    assert!(ok, "unconfirmed is not a failure: {r:#}");
    assert_eq!(Env::outcomes(&r), vec!["started_unconfirmed"]);
    assert!(
        r["items"][0]["detail"]
            .as_str()
            .unwrap()
            .contains("no Claude hook event within 2 s"),
        "{r:#}"
    );
}

#[test]
fn recover_does_not_resume_a_conversation_another_process_holds() {
    let env = Env::new();
    let w = env.w();
    let out = env.json(&[
        "launch",
        &w,
        "-t",
        "c",
        "-c",
        "claude",
        "--message",
        "hello",
    ]);
    let id = out["session"]["id"].as_str().unwrap().to_string();
    env.wait_status("c", "waiting", secs(15));
    let conv = env.fake_args(&id)[1].clone();
    env.kill_server();
    env.run(&["list"]);
    let holder = KillOnDrop(
        Command::new("/bin/sh")
            .args(["-c", "sleep 60; :", "holder", "--resume", &conv])
            .stdin(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let (ok, r) = env.json_status(&["recover", "--yes", "--spacing", "0"]);
    assert!(!ok, "{r:#}");
    assert_eq!(Env::outcomes(&r), vec!["failed"]);
    assert!(
        r["items"][0]["detail"]
            .as_str()
            .unwrap()
            .contains("already open in another process"),
        "{r:#}"
    );
    let s = env.show("c");
    assert_eq!(
        (s["launch_gen"].clone(), s["status"].clone()),
        (Value::from(1), Value::from("stopped"))
    );
    drop(holder);
    let (ok, r) = env.json_status(&["recover", "--yes", "--spacing", "0"]);
    assert!(ok, "{r:#}");
    assert_eq!(Env::outcomes(&r), vec!["up"]);
    assert_eq!(env.fake_args(&id)[..2], ["--resume".to_string(), conv]);
}

#[test]
fn known_a_shell_that_exits_non_zero_is_not_recovered() {
    let env = Env::new();
    env.add("sh", "shell", &[]);
    env.start("sh");
    env.wait_status("sh", "idle", secs(10));
    env.run(&["session", "send", "sh", "false; exit 3"]);
    env.wait_death("sh", 1);
    assert!(
        env.json(&["recover", "--dry-run"])["items"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

/// A turn that ends with background work in flight stays `running`, quiet
/// as it is, while Claude's footer shows that work; stopped from Claude's
/// task list (no hook fires) it becomes a finished turn; the next turn ends
/// as usual. Real hook commands, a real pane, real passes.
#[test]
fn a_turn_with_background_work_stays_running_until_the_work_is_gone() {
    let env = Env::new();
    let id = env.add("c", "claude", &[]);
    env.start("c");
    env.wait_status("c", "idle", secs(15));
    let db = env.db();
    let row = || db.get_session(&id).unwrap().unwrap();
    env.run(&["session", "send", "c", "bg please"]);
    env.wait_until("the turn with background work", secs(15), || {
        let s = row();
        s.status == Status::Running && s.status_detail.as_deref() == Some("background: 1 shell")
    });
    assert_eq!(row().status_source, StatusSource::Hook);
    let tmux = Tmux::new("tmux", &env.socket, secs(10));
    let quick = ReconcileOptions {
        claude_stale_running_ms: 1_000,
        ..ReconcileOptions::default()
    };
    let engine = StatusEngine::new(&db, &tmux, quick);
    // quiet for longer than the window: the footer still shows the shell
    std::thread::sleep(Duration::from_millis(2_200));
    for _ in 0..2 {
        let dry = engine.dry_pass().unwrap();
        assert!(
            dry.changes.iter().all(|c| c.to.is_none()),
            "{:?}",
            dry.changes
        );
        let r = engine.pass().unwrap();
        assert!(r.changes.iter().all(|c| c.to.is_none()), "{:?}", r.changes);
        let s = row();
        assert_eq!(
            (s.status, s.status_detail.as_deref()),
            (Status::Running, Some("background: 1 shell"))
        );
    }
    // stopped from the task list: no hook, the footer no longer counts it
    env.run(&["session", "send", "c", "bgstop"]);
    env.wait_until("the footer", secs(10), || {
        env.count_in_output("c", "stopped: bgstop") > 0
    });
    std::thread::sleep(Duration::from_millis(2_200));
    let dry = engine.dry_pass().unwrap();
    assert_eq!(
        dry.changes.iter().filter_map(|c| c.to).collect::<Vec<_>>(),
        vec![Status::Waiting]
    );
    assert_eq!(row().status, Status::Running, "a dry pass writes nothing");
    engine.pass().unwrap();
    let s = row();
    assert_eq!(
        (s.status, s.status_detail.as_deref(), s.status_source),
        (Status::Waiting, Some(TURN_COMPLETE), StatusSource::Tmux)
    );
    // the next turn ends as a hook says
    env.run(&["session", "send", "c", "hello"]);
    env.wait_until("the next turn", secs(15), || {
        let s = row();
        s.status == Status::Waiting && s.status_source == StatusSource::Hook
    });
    assert_eq!(row().status_detail.as_deref(), Some(TURN_COMPLETE));
}

// ===========================================================================
// End to end: parent notifications
// ===========================================================================

#[test]
fn wakes_skip_shell_archived_and_dialog_parents_then_arrive_exactly_once() {
    let env = Env::with_config("[inbox]\nwake_parents = true\n");
    let w = env.w();
    env.run(&["launch", &w, "-t", "boss", "-c", "claude"]);
    env.run(&["launch", &w, "-t", "arch", "-c", "claude"]);
    env.run(&["launch", &w, "-t", "shp"]);
    env.wait_status("boss", "idle", secs(15));
    env.wait_status("arch", "idle", secs(15));
    env.wait_status("shp", "idle", secs(10));
    // boss sits in a permission dialog
    env.run(&["session", "send", "boss", "perm please"]);
    env.wait_until("the permission dialog", secs(15), || {
        let s = env.show("boss");
        s["status"] == "waiting" && s["status_detail"] == "permission_prompt"
    });
    // arch is archived behind its back while its pane lives on
    let arch_id = env.show("arch")["id"].as_str().unwrap().to_string();
    env.db().set_archived(&arch_id, Some(1)).unwrap();
    // children end: two under boss, one under each other parent
    let kids = [
        ("k1", "boss", "exit 0"),
        ("k4", "boss", "exit 3"),
        ("k2", "shp", "exit 0"),
        ("k3", "arch", "exit 0"),
    ];
    let mut ids = HashMap::new();
    for (k, parent, _) in kids {
        ids.insert(k, env.add(k, "shell", &["--parent", parent]));
        env.start(k);
    }
    for (k, _, how) in kids {
        env.wait_status(k, "idle", secs(10));
        env.run(&["session", "send", k, how]);
    }
    for (k, _, _) in kids {
        env.wait_death(k, 1);
    }
    for _ in 0..6 {
        env.run(&["list"]);
        std::thread::sleep(Duration::from_millis(100));
    }
    for p in ["boss", "shp", "arch"] {
        assert_eq!(
            env.count_in_output(p, "[agent-swarm from:"),
            0,
            "{p} was typed into"
        );
    }
    assert_eq!(
        env.json(&["inbox", "peek", "boss"])
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // boss finishes a turn: now it is at its prompt and gets one line with
    // both items, exactly once, however many passes race for it
    env.run(&["session", "send", "boss", "carry on"]);
    let line = format!(
        "got: [agent-swarm from:{}] stopped process exited cleanly | [agent-swarm from:{}] error process exited with status 3",
        ids["k1"], ids["k4"]
    );
    let deadline = Instant::now() + secs(30);
    while env.count_in_output("boss", "got: [agent-swarm from:") == 0 {
        assert!(Instant::now() < deadline, "boss was never woken");
        let racers: Vec<Child> = (0..6)
            .map(|_| {
                env.cmd()
                    .arg("status")
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap()
            })
            .collect();
        for mut c in racers {
            c.wait().unwrap();
        }
    }
    for _ in 0..3 {
        let racers: Vec<Child> = (0..6)
            .map(|_| {
                env.cmd()
                    .arg("list")
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap()
            })
            .collect();
        for mut c in racers {
            c.wait().unwrap();
        }
    }
    assert_eq!(
        env.count_in_output("boss", &line),
        1,
        "the wake line differs or came twice"
    );
    assert_eq!(env.count_in_output("boss", "got: [agent-swarm from:"), 1);
    let db = env.db();
    let boss = env.show("boss");
    let boss_id = boss["id"].as_str().unwrap();
    assert_eq!(
        db.count_events(boss_id, "wake").unwrap(),
        1,
        "one wake event"
    );
    // waking does not drain the inbox
    assert_eq!(
        env.json(&["inbox", "peek", "boss"])
            .as_array()
            .unwrap()
            .len(),
        2
    );
    // shells and archived sessions are still never typed into; their items wait
    for p in ["shp", "arch"] {
        assert_eq!(env.count_in_output(p, "[agent-swarm from:"), 0, "{p}");
    }
    let pending: Vec<String> = db
        .pending_wakes()
        .unwrap()
        .into_iter()
        .map(|w| w.from_session_id)
        .collect();
    assert!(
        pending.contains(&ids["k2"]) && pending.contains(&ids["k3"]),
        "{pending:?}"
    );
    assert!(!pending.contains(&ids["k1"]));
}

/// `launch` whose start fails after the add: no error (the session was
/// created), `start_error` says why, no message went out, and the session
/// is there, not running. A failed add is still an error.
#[test]
fn a_launch_whose_start_fails_returns_the_created_session_with_the_error() {
    use agent_swarm::core::manager::NewSession;
    let env = Env::new();
    let mut ctx = env.ctx();
    // a tmux that cannot be run: the add does not need it, the start does
    ctx.tmux = Tmux::new(
        env.path("no-such-tmux").to_str().unwrap(),
        &env.socket,
        secs(10),
    );
    let req = NewSession {
        path: env.work.clone(),
        title: Some("broken".into()),
        tool: Some("shell".into()),
        no_parent: true,
        ..NewSession::default()
    };
    let out = ctx
        .launch_session(req.clone(), Some("echo hi"), secs(5))
        .unwrap();
    let e = out.start_error.expect("a start error");
    assert!(!e.is_empty());
    assert!(!out.message_sent);
    assert_eq!(out.note, None);
    assert_eq!(out.session.title, "broken");
    let stored = env.db().get_session(&out.session.id).unwrap().unwrap();
    assert_eq!(stored.title, "broken");
    assert_ne!(stored.status, Status::Running, "{stored:?}");
    // a failed add: an error, and nothing created
    let bad = NewSession {
        path: env.path("no-such-dir"),
        title: Some("nowhere".into()),
        ..req
    };
    assert!(ctx.launch_session(bad, None, secs(5)).is_err());
    let titles: Vec<String> = env
        .db()
        .list_sessions(true)
        .unwrap()
        .into_iter()
        .map(|s| s.title)
        .collect();
    assert_eq!(titles, ["broken"]);
}
