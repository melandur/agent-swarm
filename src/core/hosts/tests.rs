//! The pure parts of the machine watchers: every state transition, the
//! polling schedule, connect turns, clock offsets, cache decisions and the
//! preview answer. No thread runs ssh here (the workers are tested with the
//! fake ssh in `tests/hosts_fake.rs`).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::atomic::AtomicUsize;

use super::*;
use crate::core::api::HostInfo;

const INTERVAL: Duration = Duration::from_secs(2);
const KEEPALIVE: Duration = Duration::from_secs(5);

fn sel() -> GroupSelection {
    GroupSelection::Groups(vec!["herald".into()])
}

fn machine() -> Machine {
    Machine::new(sel(), INTERVAL, KEEPALIVE)
}

fn host() -> Remote {
    Remote {
        name: "nugget".into(),
        dest: "nugget".into(),
        bin: "agent-swarm".into(),
    }
}

/// One error of every kind.
fn every_error() -> Vec<SshError> {
    vec![
        SshError::NotConnected("nugget".into()),
        SshError::AuthFailed {
            host: "nugget".into(),
            dest: "nugget".into(),
        },
        SshError::HostKey {
            host: "nugget".into(),
            dest: "nugget".into(),
        },
        SshError::unreachable(
            "nugget",
            "ssh: connect to host nugget port 22: Connection refused",
        ),
        SshError::Timeout {
            host: "nugget".into(),
            op: "run",
            ms: 700,
        },
        SshError::NotFound("ssh".into()),
        SshError::RemoteMissing {
            host: "nugget".into(),
            bin: "agent-swarm".into(),
        },
        SshError::RemoteTooOld {
            host: "nugget".into(),
        },
        SshError::OtherProto {
            host: "nugget".into(),
            proto: 9,
            ours: api::PROTO,
        },
        SshError::protocol("nugget", "no answer line"),
        SshError::SessionRefused {
            host: "nugget".into(),
        },
        SshError::failed("nugget", Some(1), "boom"),
        SshError::Runtime("path too long".into()),
        SshError::Spawn(std::io::Error::other("spawn")),
    ]
}

fn expected_problem(e: &SshError) -> Problem {
    match e {
        SshError::AuthFailed { .. } => Problem::LoginFailed,
        SshError::HostKey { .. } => Problem::UnknownHostKey,
        SshError::Unreachable { .. } => Problem::Unreachable,
        SshError::RemoteMissing { .. } => Problem::AgentSwarmMissing,
        SshError::RemoteTooOld { .. } | SshError::OtherProto { .. } => Problem::NeedsUpdate,
        SshError::Timeout { .. } => Problem::TimedOut,
        SshError::NotFound(_) => Problem::SshMissing,
        SshError::SessionRefused { .. } => Problem::SessionsFull,
        _ => Problem::Error,
    }
}

fn failed(open: bool) -> HostState {
    HostState::Failed(Failure {
        problem: Problem::Error,
        detail: "x".into(),
        connection_open: open,
    })
}

/// A machine put directly in `state`, its timers as a worker would have
/// them.
fn in_state(state: HostState, now: Instant) -> Machine {
    let mut m = machine();
    m.state = state;
    if m.state.open() {
        m.use_open(now);
    } else if m.state.closed() {
        m.watch(now);
    } else {
        m.idle();
    }
    m
}

/// Every state.
fn every_state() -> Vec<HostState> {
    vec![
        HostState::NotConnected,
        HostState::Waiting,
        HostState::Connecting,
        HostState::Connected,
        failed(true),
        failed(false),
        HostState::Lost,
    ]
}

fn reports(fx: &[Effect]) -> Vec<HostState> {
    fx.iter()
        .filter_map(|e| match e {
            Effect::Report(s) => Some(s.clone()),
            _ => None,
        })
        .collect()
}

fn never_connects(fx: &[Effect]) {
    assert!(
        !fx.iter()
            .any(|e| matches!(e, Effect::Connect | Effect::RequestTurn)),
        "a login by itself: {fx:?}"
    );
}

// ----- labels and problems --------------------------------------------------------

#[test]
fn every_error_has_its_problem_and_label() {
    for e in every_error() {
        assert_eq!(Problem::of(&e), expected_problem(&e), "{e:?}");
    }
    let labels: Vec<&str> = [
        Problem::Unreachable,
        Problem::LoginFailed,
        Problem::UnknownHostKey,
        Problem::AgentSwarmMissing,
        Problem::NeedsUpdate,
    ]
    .iter()
    .map(|p| p.label())
    .collect();
    // the words of section 8.1
    assert_eq!(
        labels,
        [
            "⚠ unreachable",
            "⚠ login failed",
            "⚠ unknown host key",
            "⚠ agent-swarm not found",
            "⚠ needs update"
        ]
    );
    assert_eq!(HostState::Lost.label(), "⚠ connection lost");
    assert_eq!(HostState::NotConnected.label(), "not connected");
    let f = Failure::new(
        &SshError::AuthFailed {
            host: "nugget".into(),
            dest: "me@nugget".into(),
        },
        false,
    );
    assert!(f.detail.contains("ssh me@nugget"), "{}", f.detail);
    assert_eq!(HostState::Failed(f).label(), "⚠ login failed");
}

#[test]
fn failure_details_from_the_other_machine_carry_no_control_characters() {
    let e = SshError::failed("nugget", Some(1), "bad\u{1b}[2Jthing");
    let f = Failure::new(&e, true);
    assert!(!f.detail.contains('\u{1b}'), "{}", f.detail);
}

// ----- start ----------------------------------------------------------------------

#[test]
fn start_uses_an_open_connection_queues_auto_and_waits_otherwise() {
    let now = Instant::now();
    let err = SshError::Runtime("bad runtime dir".into());
    let cases: Vec<(Result<Check, &SshError>, bool, HostState, bool)> = vec![
        (Ok(Check::Open), false, HostState::Connected, false),
        (Ok(Check::Open), true, HostState::Connected, false),
        (Ok(Check::Closed), false, HostState::NotConnected, false),
        (Ok(Check::Stale), false, HostState::NotConnected, false),
        (Ok(Check::Closed), true, HostState::Waiting, true),
        (Ok(Check::Stale), true, HostState::Waiting, true),
        (Err(&err), true, HostState::Waiting, true),
    ];
    for (check, auto, want, turn) in cases {
        let mut m = machine();
        let fx = m.start(check, auto, now);
        assert_eq!(fx[0], Effect::Report(want.clone()), "{check:?} {auto}");
        assert_eq!(m.state(), &want);
        assert_eq!(fx.contains(&Effect::RequestTurn), turn, "{fx:?}");
        assert!(!fx.contains(&Effect::Connect));
    }
    // a check that failed, manual: failed, connection not open
    let mut m = machine();
    let fx = m.start(Err(&err), false, now);
    assert_eq!(
        fx,
        [Effect::Report(HostState::Failed(Failure::new(&err, false)))]
    );
    assert_eq!(m.due(now + INTERVAL), Some(Work::Check));
    // open: fetch at once
    let mut m = machine();
    m.start(Ok(Check::Open), false, now);
    assert_eq!(m.due(now), Some(Work::Fetch));
    // not connected: a look per interval, not before
    let mut m = machine();
    m.start(Ok(Check::Closed), false, now);
    assert_eq!(m.due(now), None);
    assert_eq!(m.deadline(), Some(now + INTERVAL));
    assert_eq!(m.due(now + INTERVAL), Some(Work::Check));
    // waiting: nothing timed
    let mut m = machine();
    m.start(Ok(Check::Closed), true, now);
    assert_eq!(m.deadline(), None);
    assert_eq!(m.due(now + Duration::from_secs(3600)), None);
}

// ----- connect, turns, connect results --------------------------------------------

#[test]
fn connect_queues_from_every_closed_state_only() {
    let now = Instant::now();
    for s in every_state() {
        let mut m = in_state(s.clone(), now);
        let fx = m.command(HostCmd::Connect, now);
        if s.closed() {
            assert_eq!(
                fx,
                [Effect::Report(HostState::Waiting), Effect::RequestTurn],
                "{s:?}"
            );
            assert_eq!(m.deadline(), None, "nothing timed while waiting");
        } else {
            assert!(fx.is_empty(), "{s:?}: {fx:?}");
            assert_eq!(m.state(), &s);
        }
    }
    // failed with the connection open: tries the fetch again now
    let later = now + Duration::from_secs(1);
    let mut m = in_state(failed(true), now);
    m.next_fetch = Some(now + RETRY_SLOW);
    m.command(HostCmd::Connect, later);
    assert_eq!(m.due(later), Some(Work::Fetch));
}

#[test]
fn a_turn_starts_the_connect_only_while_waiting() {
    let now = Instant::now();
    for s in every_state() {
        let mut m = in_state(s.clone(), now);
        let fx = m.turn(now);
        if s == HostState::Waiting {
            assert_eq!(fx, [Effect::Report(HostState::Connecting), Effect::Connect]);
        } else {
            assert_eq!(fx, [Effect::ReleaseTurn], "{s:?}");
            assert_eq!(m.state(), &s);
        }
    }
}

#[test]
fn a_connect_that_succeeds_fetches_at_once() {
    let now = Instant::now();
    let mut m = in_state(HostState::Connecting, now);
    let fx = m.connected(Ok(()), now);
    assert_eq!(
        fx,
        [Effect::ReleaseTurn, Effect::Report(HostState::Connected)]
    );
    assert_eq!(m.due(now), Some(Work::Fetch));
}

#[test]
fn a_connect_that_fails_is_reported_and_never_retried_by_itself() {
    let now = Instant::now();
    for e in every_error() {
        let mut m = in_state(HostState::Connecting, now);
        let fx = m.connected(Err(&e), now);
        assert_eq!(fx[0], Effect::ReleaseTurn);
        assert_eq!(
            m.state(),
            &HostState::Failed(Failure {
                problem: expected_problem(&e),
                detail: e.to_string(),
                connection_open: false,
            }),
            "{e:?}"
        );
        // an hour of looks that find nothing: never a connect
        let mut t = now;
        for _ in 0..1800 {
            t += INTERVAL;
            assert_eq!(m.due(t), Some(Work::Check));
            never_connects(&m.checked(Ok(Check::Closed), t));
            never_connects(&m.checked(Ok(Check::Stale), t));
            never_connects(&m.checked(Err(&e), t));
        }
        assert!(matches!(m.state(), HostState::Failed(_)));
        // a connection that appears is used
        let fx = m.checked(Ok(Check::Open), t);
        assert_eq!(reports(&fx), [HostState::Connected]);
        assert_eq!(m.due(t), Some(Work::Fetch));
    }
}

// ----- fetch results --------------------------------------------------------------

#[test]
fn fetch_errors_in_each_open_state() {
    let now = Instant::now();
    for start in [HostState::Connected, failed(true)] {
        for e in every_error() {
            let mut m = in_state(start.clone(), now);
            let fx = m.fetched(Err(&e), now);
            never_connects(&fx);
            match &e {
                SshError::NotConnected(_) => {
                    assert_eq!(m.state(), &HostState::Lost, "{e:?}");
                    assert_eq!(reports(&fx), [HostState::Lost]);
                    assert_eq!(m.due(now + INTERVAL), Some(Work::Check));
                }
                e if permanent(e) => {
                    assert_eq!(
                        m.state(),
                        &HostState::Failed(Failure::new(e, true)),
                        "{e:?}"
                    );
                    // retried slowly, kept alive in between
                    assert_eq!(m.next_fetch, Some(now + RETRY_SLOW));
                    assert_eq!(m.due(now + KEEPALIVE), Some(Work::Check));
                }
                e => {
                    assert!(
                        fx.contains(&Effect::FetchFailed {
                            error: e.to_string(),
                            consecutive: 1,
                            log: true
                        }),
                        "{fx:?}"
                    );
                    if start == HostState::Connected {
                        // one failure does not end "connected"
                        assert_eq!(m.state(), &HostState::Connected, "{e:?}");
                        assert_eq!(m.next_fetch, Some(now + INTERVAL));
                    } else {
                        assert_eq!(m.state(), &HostState::Failed(Failure::new(e, true)));
                        assert_eq!(m.next_fetch, Some(now + RETRY_SLOW));
                    }
                }
            }
        }
    }
}

#[test]
fn failed_fetches_in_a_row_end_connected_and_a_good_one_restores_it() {
    let now = Instant::now();
    let e = SshError::Timeout {
        host: "nugget".into(),
        op: "run",
        ms: 700,
    };
    let mut m = in_state(HostState::Connected, now);
    let mut t = now;
    for i in 1..SOFT_FAILURE_LIMIT {
        let fx = m.fetched(Err(&e), t);
        assert!(reports(&fx).is_empty());
        assert_eq!(m.soft_failures, i);
        t += INTERVAL;
    }
    // a good one in between resets the count
    m.fetched(Ok(()), t);
    assert_eq!(m.soft_failures, 0);
    for _ in 0..SOFT_FAILURE_LIMIT {
        t += INTERVAL;
        m.fetched(Err(&e), t);
    }
    assert_eq!(
        m.state(),
        &HostState::Failed(Failure {
            problem: Problem::TimedOut,
            detail: e.to_string(),
            connection_open: true
        })
    );
    assert_eq!(m.next_fetch, Some(t + RETRY_SLOW));
    let fx = m.fetched(Ok(()), t + RETRY_SLOW);
    assert_eq!(reports(&fx), [HostState::Connected]);
    assert_eq!(m.next_fetch, Some(t + RETRY_SLOW + INTERVAL));
}

/// The fetch failures that are to be logged (at warn) among `fx`.
fn logged(fx: &[Effect]) -> usize {
    fx.iter()
        .filter(|e| matches!(e, Effect::FetchFailed { log: true, .. }))
        .count()
}

/// A machine whose fetches fail and succeed in turn logs its failure
/// once, not every time; again only once the gap has passed.
#[test]
fn a_flickering_machine_logs_its_failed_fetches_once_per_gap() {
    let now = Instant::now();
    let e = SshError::Timeout {
        host: "nugget".into(),
        op: "run",
        ms: 700,
    };
    let mut m = in_state(HostState::Connected, now);
    let mut t = now;
    let mut logs = 0;
    let mut failures = 0;
    for _ in 0..10 {
        let fx = m.fetched(Err(&e), t);
        failures += fx
            .iter()
            .filter(|x| matches!(x, Effect::FetchFailed { consecutive: 1, .. }))
            .count();
        logs += logged(&fx);
        t += INTERVAL;
        assert!(m.fetched(Ok(()), t).is_empty());
        t += INTERVAL;
    }
    assert_eq!(
        (failures, logs),
        (10, 1),
        "every failure is told, one logged"
    );
    // the first one was logged at `now`: just before the gap ends, not yet
    let before = now + FAIL_LOG_GAP - Duration::from_millis(1);
    assert_eq!(logged(&m.fetched(Err(&e), before)), 0);
    m.fetched(Ok(()), before);
    // exactly at its end: logged again, and the gap starts anew there
    let end = now + FAIL_LOG_GAP;
    let fx = m.fetched(Err(&e), end);
    assert_eq!(
        fx,
        [Effect::FetchFailed {
            error: e.to_string(),
            consecutive: 1,
            log: true
        }]
    );
    m.fetched(Ok(()), end);
    assert_eq!(logged(&m.fetched(Err(&e), end + INTERVAL)), 0);
    m.fetched(Ok(()), end + INTERVAL);

    // failures in a row: the first one only, also past the limit
    let mut m = in_state(HostState::Connected, now);
    let mut t = now;
    let mut logs = 0;
    for _ in 0..SOFT_FAILURE_LIMIT + 3 {
        logs += logged(&m.fetched(Err(&e), t));
        t += FAIL_LOG_GAP;
    }
    assert_eq!(logs, 1);
    assert!(matches!(m.state(), HostState::Failed(_)));
    // a failure that ends the machine (permanent) or loses it is not a
    // soft failure and never counts as the logged one
    let mut m = in_state(HostState::Connected, now);
    let gone = SshError::NotConnected("nugget".into());
    assert_eq!(logged(&m.fetched(Err(&gone), now)), 0);
    let mut m = in_state(HostState::Connected, now);
    let missing = SshError::RemoteMissing {
        host: "nugget".into(),
        bin: "agent-swarm".into(),
    };
    assert_eq!(logged(&m.fetched(Err(&missing), now)), 0);
    m.fetched(Ok(()), now);
    assert_eq!(logged(&m.fetched(Err(&e), now)), 1);
}

#[test]
fn fetch_results_outside_an_open_state_change_nothing() {
    let now = Instant::now();
    for s in every_state().into_iter().filter(|s| !s.open()) {
        for r in [Ok(()), Err(&SshError::NotConnected("nugget".into()))] {
            let mut m = in_state(s.clone(), now);
            assert!(m.fetched(r, now).is_empty());
            assert_eq!(m.state(), &s);
        }
    }
}

// ----- check results --------------------------------------------------------------

#[test]
fn check_results_in_every_state() {
    let now = Instant::now();
    let t = now + Duration::from_secs(1);
    let err = SshError::Timeout {
        host: "nugget".into(),
        op: "check",
        ms: 5000,
    };
    for s in every_state() {
        for r in [
            Ok(Check::Open),
            Ok(Check::Closed),
            Ok(Check::Stale),
            Err(&err),
        ] {
            let mut m = in_state(s.clone(), now);
            let fx = m.checked(r, t);
            never_connects(&fx);
            let want = if s.open() {
                if matches!(r, Ok(Check::Closed | Check::Stale)) {
                    HostState::Lost
                } else {
                    s.clone()
                }
            } else if s.closed() && matches!(r, Ok(Check::Open)) {
                HostState::Connected
            } else {
                s.clone()
            };
            assert_eq!(m.state(), &want, "{s:?} {r:?}");
            assert_eq!(
                reports(&fx),
                if want == s {
                    vec![]
                } else {
                    vec![want.clone()]
                }
            );
            // when the next check is
            if want.open() && s.open() {
                assert_eq!(m.next_check, Some(t + KEEPALIVE), "{s:?} {r:?}");
            } else if want.closed() {
                assert_eq!(m.next_check, Some(t + INTERVAL), "{s:?} {r:?}");
            } else if want.is_connected() {
                assert_eq!(m.due(t), Some(Work::Fetch));
            } else {
                assert_eq!(m.deadline(), None, "{s:?}");
            }
        }
    }
}

// ----- disconnect ----------------------------------------------------------------

#[test]
fn disconnect_in_every_state() {
    let now = Instant::now();
    for s in every_state() {
        let mut m = in_state(s.clone(), now);
        let fx = m.command(HostCmd::Disconnect, now);
        if s.open() {
            assert_eq!(fx, [Effect::Disconnect], "{s:?}");
            assert_eq!(m.state(), &s);
            // closed: not connected, watching
            let mut ok = m.clone();
            assert_eq!(
                reports(&ok.disconnected(Ok(()), now)),
                [HostState::NotConnected]
            );
            assert_eq!(ok.due(now + INTERVAL), Some(Work::Check));
            // failed: still open, said so
            let e = SshError::failed("nugget", Some(255), "exit request failed");
            assert_eq!(
                m.disconnected(Err(&e), now),
                [Effect::DisconnectFailed(e.to_string())]
            );
            assert_eq!(m.state(), &s);
        } else if s == HostState::Waiting {
            assert_eq!(
                fx,
                [Effect::ReleaseTurn, Effect::Report(HostState::NotConnected)]
            );
        } else if s.closed() {
            assert_eq!(m.state(), &HostState::NotConnected, "{s:?}");
            assert_eq!(
                reports(&fx),
                if s == HostState::NotConnected {
                    vec![]
                } else {
                    vec![HostState::NotConnected]
                }
            );
            assert!(!fx.contains(&Effect::Disconnect));
        } else {
            // connecting: the worker is inside the connect; nothing here
            assert!(fx.is_empty());
        }
    }
}

// ----- the polling schedule -------------------------------------------------------

/// The times of the work a machine does from `from` to `until`, every
/// fetch and check succeeding (`open` says what a check finds).
fn timeline(m: &mut Machine, from: Instant, until: Instant, open: bool) -> Vec<(u64, Work)> {
    let mut out = Vec::new();
    let mut t = from;
    while let Some(d) = m.deadline() {
        t = t.max(d);
        if t > until {
            break;
        }
        let w = m.due(t).unwrap();
        out.push((u64::try_from((t - from).as_millis()).unwrap(), w));
        match w {
            Work::Fetch => m.fetched(Ok(()), t),
            Work::Check => m.checked(Ok(if open { Check::Open } else { Check::Closed }), t),
        };
    }
    out
}

#[test]
fn schedule_connected_folded_suspended_failing_and_not_connected() {
    use Work::{Check as C, Fetch as F};
    let now = Instant::now();
    let end = now + Duration::from_secs(20);

    // normal: a fetch every interval (each one counts as a use: no checks)
    let mut m = in_state(HostState::Connected, now);
    let t = timeline(&mut m, now, end, true);
    assert_eq!(t, (0..=10).map(|i| (i * 2000, F)).collect::<Vec<_>>());

    // folded: every 10 s, kept alive in between
    let mut m = in_state(HostState::Connected, now);
    m.command(HostCmd::Folded(true), now);
    assert_eq!(
        timeline(&mut m, now, end, true),
        [(5000, C), (10_000, F), (15_000, C), (20_000, F)]
    );
    // unfolded: at once
    let later = now + Duration::from_secs(21);
    m.command(HostCmd::Folded(false), later);
    assert_eq!(m.due(later), Some(F));
    // folding again twice changes nothing the second time
    m.command(HostCmd::Folded(true), later);
    let next = m.next_fetch;
    m.command(HostCmd::Folded(true), later + INTERVAL);
    assert_eq!(m.next_fetch, next);

    // no groups chosen yet: slowly (only the list of groups is fetched)
    let mut m = Machine::new(GroupSelection::Nothing, INTERVAL, KEEPALIVE);
    m.start(Ok(Check::Open), false, now);
    assert_eq!(
        timeline(&mut m, now, end, true),
        [(0, F), (5000, C), (10_000, F), (15_000, C), (20_000, F)]
    );

    // suspended: keep-alives only, then a fetch at once
    let mut m = in_state(HostState::Connected, now);
    m.command(HostCmd::Suspended(true), now);
    assert_eq!(
        timeline(&mut m, now, end, true),
        [(5000, C), (10_000, C), (15_000, C), (20_000, C)]
    );
    m.command(HostCmd::Suspended(false), end);
    assert_eq!(m.due(end), Some(F));

    // failing with the connection open: slowly, kept alive in between
    let mut m = in_state(HostState::Connected, now);
    let e = SshError::RemoteMissing {
        host: "nugget".into(),
        bin: "agent-swarm".into(),
    };
    m.fetched(Err(&e), now);
    let mut work = Vec::new();
    while let Some(t) = m.deadline() {
        if t > now + Duration::from_secs(60) {
            break;
        }
        let w = m.due(t).unwrap();
        work.push(((t - now).as_secs(), w));
        match w {
            F => m.fetched(Err(&e), t),
            C => m.checked(Ok(Check::Open), t),
        };
    }
    assert_eq!(
        work.iter().filter(|(_, w)| *w == F).collect::<Vec<_>>(),
        [&(30, F), &(60, F)]
    );
    assert!(work.iter().filter(|(_, w)| *w == C).count() >= 10);

    // not connected (and lost, and failed to connect): a look per interval
    for s in [HostState::NotConnected, HostState::Lost, failed(false)] {
        let mut m = in_state(s, now);
        assert_eq!(
            timeline(&mut m, now, now + Duration::from_secs(6), false),
            [(2000, C), (4000, C), (6000, C)]
        );
    }
    // waiting and connecting: nothing timed
    for s in [HostState::Waiting, HostState::Connecting] {
        let m = in_state(s, now);
        assert_eq!(m.deadline(), None);
    }
}

#[test]
fn group_changes_and_refresh_fetch_at_once() {
    let now = Instant::now();
    let t = now + Duration::from_millis(300);
    let mut m = in_state(HostState::Connected, now);
    m.fetched(Ok(()), now);
    assert_eq!(m.due(t), None);
    m.command(HostCmd::SetGroups(GroupSelection::All), t);
    assert_eq!(m.groups(), &GroupSelection::All);
    assert_eq!(m.due(t), Some(Work::Fetch));
    m.fetched(Ok(()), t);
    m.command(HostCmd::Refresh, t);
    assert_eq!(m.due(t), Some(Work::Fetch));
    // not connected: a refresh looks for a connection now
    let mut m = in_state(HostState::NotConnected, now);
    m.command(HostCmd::Refresh, t);
    assert_eq!(m.due(t), Some(Work::Check));
    // groups set while not connected: kept, nothing timed changes
    m.checked(Ok(Check::Closed), t);
    m.command(HostCmd::SetGroups(GroupSelection::Nothing), t);
    assert_eq!(m.groups(), &GroupSelection::Nothing);
    assert_eq!(m.due(t), None);
    // waiting: refresh does nothing
    let mut m = in_state(HostState::Waiting, now);
    assert!(m.command(HostCmd::Refresh, t).is_empty());
    assert_eq!(m.deadline(), None);
}

#[test]
fn periods_at_their_boundaries() {
    let c = HostState::Connected;
    let all = GroupSelection::All;
    assert_eq!(fetch_period(&c, &all, false, INTERVAL), INTERVAL);
    assert_eq!(fetch_period(&c, &all, true, INTERVAL), SLOW_POLL);
    // a long interval is never shortened
    let long = Duration::from_secs(60);
    assert_eq!(fetch_period(&c, &all, true, long), long);
    assert_eq!(fetch_period(&failed(true), &all, false, long), long);
    assert_eq!(
        fetch_period(&c, &GroupSelection::Nothing, false, INTERVAL),
        SLOW_POLL
    );
    assert_eq!(
        fetch_period(&failed(true), &all, false, INTERVAL),
        RETRY_SLOW
    );
    // an empty list asks for as little as nothing chosen (only the list of
    // groups comes back): slowly; one name, even `""`, is a real choice
    assert_eq!(
        fetch_period(&c, &GroupSelection::Groups(vec![]), false, INTERVAL),
        SLOW_POLL
    );
    assert_eq!(
        fetch_period(&c, &GroupSelection::Groups(vec![]), false, long),
        long
    );
    for one in ["herald", ""] {
        let l = GroupSelection::Groups(vec![one.into()]);
        assert_eq!(fetch_period(&c, &l, false, INTERVAL), INTERVAL, "{one:?}");
    }
    assert_eq!(check_period(&c, INTERVAL, KEEPALIVE), KEEPALIVE);
    assert_eq!(check_period(&failed(true), INTERVAL, KEEPALIVE), KEEPALIVE);
    for s in [HostState::NotConnected, HostState::Lost, failed(false)] {
        assert_eq!(check_period(&s, INTERVAL, KEEPALIVE), INTERVAL);
    }
    assert_eq!(keepalive_period(0), Duration::from_millis(200));
    assert_eq!(keepalive_period(2), Duration::from_millis(666));
    assert_eq!(keepalive_period(15), Duration::from_secs(5));
    assert_eq!(keepalive_period(60), Duration::from_secs(5));
    assert_eq!(keepalive_period(u64::MAX), Duration::from_secs(5));
    // a zero interval is not a busy loop
    let m = Machine::new(sel(), Duration::ZERO, Duration::ZERO);
    assert_eq!(m.interval, MIN_INTERVAL);
    assert_eq!(m.keepalive, MIN_INTERVAL);
}

/// Every group unticked (an empty list) is polled like nothing chosen, and
/// a real choice made after it is fetched at once and then at the interval.
#[test]
fn an_empty_list_of_groups_is_polled_slowly() {
    let now = Instant::now();
    let mut m = Machine::new(GroupSelection::Groups(vec![]), INTERVAL, KEEPALIVE);
    m.start(Ok(Check::Open), false, now);
    assert_eq!(m.due(now), Some(Work::Fetch));
    let t = now + Duration::from_millis(300);
    assert!(m.fetched(Ok(()), t).is_empty());
    assert_eq!(m.next_fetch, Some(t + SLOW_POLL));
    assert_eq!(m.due(t + INTERVAL), None);
    assert_eq!(m.due(t + KEEPALIVE), Some(Work::Check), "kept alive only");
    assert_eq!(m.due(t + SLOW_POLL), Some(Work::Fetch));
    // a failed fetch does not speed it up either
    let e = SshError::protocol("nugget", "no answer line");
    m.fetched(Err(&e), t);
    assert_eq!(m.next_fetch, Some(t + SLOW_POLL));
    m.fetched(Ok(()), t);
    // a real choice: at once, then at the interval
    let u = t + Duration::from_secs(1);
    m.command(HostCmd::SetGroups(sel()), u);
    assert_eq!(m.due(u), Some(Work::Fetch));
    m.fetched(Ok(()), u);
    assert_eq!(m.next_fetch, Some(u + INTERVAL));
    // and back to the empty list: slowly again after the next fetch
    m.command(HostCmd::SetGroups(GroupSelection::Groups(vec![])), u);
    assert_eq!(m.due(u), Some(Work::Fetch));
    m.fetched(Ok(()), u);
    assert_eq!(m.next_fetch, Some(u + SLOW_POLL));
}

// ----- connect turns -------------------------------------------------------------

#[test]
fn connects_take_turns_in_the_order_asked() {
    let mut t = Turns::default();
    assert!(t.request(2));
    assert!(t.request(2), "asking again keeps it");
    assert!(!t.request(0));
    assert!(!t.request(1));
    assert!(!t.request(0), "queued once");
    assert_eq!(t.waiting(), [0, 1]);
    // leaving the queue does not pass anything on
    assert_eq!(t.release(0), None);
    assert_eq!(t.waiting(), [1]);
    assert_eq!(t.holder(), Some(2));
    // releasing the turn hands it to the next
    assert_eq!(t.release(2), Some(1));
    assert_eq!(t.holder(), Some(1));
    assert!(t.request(1));
    assert_eq!(t.release(1), None);
    assert_eq!(t.holder(), None);
    // one that is neither holder nor queued
    assert_eq!(t.release(7), None);
    assert_eq!(t, Turns::default());
    // after the last one leaves, the next asker gets it at once
    assert!(t.request(3));
}

/// The shell's handoff under real threads: never two connects at once,
/// every asker gets its turn.
#[test]
fn turns_under_threads_never_overlap() {
    let n = 8;
    let (senders, receivers): (Vec<_>, Vec<_>) = (0..n).map(|_| mpsc::channel()).unzip();
    let shared = Arc::new(Shared {
        turns: Mutex::new(Turns::default()),
        wake: senders,
        stop: Arc::new(AtomicBool::new(false)),
    });
    let active = Arc::new(AtomicUsize::new(0));
    let done = Arc::new(AtomicUsize::new(0));
    let threads: Vec<_> = receivers
        .into_iter()
        .enumerate()
        .map(|(i, rx)| {
            let (shared, active, done) = (shared.clone(), active.clone(), done.clone());
            std::thread::spawn(move || {
                for _ in 0..5 {
                    if !shared.turns().request(i) {
                        loop {
                            match rx.recv_timeout(Duration::from_secs(10)).unwrap() {
                                Msg::Turn => break,
                                _ => continue,
                            }
                        }
                    }
                    assert_eq!(active.fetch_add(1, Ordering::SeqCst), 0, "two at once");
                    std::thread::sleep(Duration::from_millis(1));
                    active.fetch_sub(1, Ordering::SeqCst);
                    shared.release(i);
                }
                done.fetch_add(1, Ordering::SeqCst);
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    assert_eq!(done.load(Ordering::SeqCst), n);
    assert_eq!(*shared.turns(), Turns::default());
}

// ----- clocks ---------------------------------------------------------------------

#[test]
fn clock_offset_from_the_middle_of_the_round_trip() {
    // same clocks, 100 ms round trip: answered in the middle
    let c = ClockOffset::estimate(1_000_000, 1_000_100, 1_000_050).unwrap();
    assert_eq!((c.offset_ms, c.seconds, c.applied), (0, 0, false));
    assert_eq!(c.applied_s(), 0);
    // ahead 3.4 s
    let c = ClockOffset::estimate(1_000_000, 1_000_100, 1_003_450).unwrap();
    assert_eq!((c.offset_ms, c.seconds, c.applied), (3400, 3, true));
    assert_eq!(c.applied_s(), 3);
    // behind 2.5 s: rounded away from zero
    let c = ClockOffset::estimate(1_000_000, 1_000_000, 997_500).unwrap();
    assert_eq!((c.offset_ms, c.seconds, c.applied), (-2500, -3, true));
    assert_eq!(c.applied_s(), -3);
    // an odd round trip: the middle is rounded down
    let c = ClockOffset::estimate(0, 3, 10).unwrap();
    assert_eq!(c.offset_ms, 9);
    // the boundary: exactly 2 s does not count, a ms more does
    for (ms, applied) in [
        (2000, false),
        (2001, true),
        (-2000, false),
        (-2001, true),
        (1999, false),
        (0, false),
    ] {
        let c = ClockOffset::from_ms(ms);
        assert_eq!(c.applied, applied, "{ms}");
        assert_eq!(c.applied_s(), if applied { c.seconds } else { 0 });
    }
    assert_eq!(ClockOffset::from_ms(1499).seconds, 1);
    assert_eq!(ClockOffset::from_ms(1500).seconds, 2);
    assert_eq!(ClockOffset::from_ms(-1499).seconds, -1);
    assert_eq!(ClockOffset::from_ms(-1500).seconds, -2);
    // a remote clock far off, both ways, without overflow
    let c = ClockOffset::estimate(i64::MIN + 1, i64::MIN + 1, i64::MAX).unwrap();
    assert_eq!(c.offset_ms, i64::MAX);
    assert!(c.applied && c.seconds > 0);
    let c = ClockOffset::estimate(i64::MAX, i64::MAX, 1).unwrap();
    assert_eq!(c.offset_ms, 1 - i64::MAX);
    assert!(c.applied && c.seconds < 0);
    let c = ClockOffset::from_ms(i64::MIN);
    assert!(c.applied && c.seconds == i64::MIN / 1000 - 1);
    // a year ahead
    let year = 365 * 86_400_000_i64;
    let c = ClockOffset::estimate(
        1_700_000_000_000,
        1_700_000_000_010,
        1_700_000_000_005 + year,
    )
    .unwrap();
    assert_eq!(c.seconds, year / 1000);
    // this machine's clock stepped back during the call: still the middle
    let c = ClockOffset::estimate(1_000_100, 1_000_000, 1_000_050).unwrap();
    assert_eq!(c.offset_ms, 0);
    // no clock in the answer
    assert_eq!(ClockOffset::estimate(1, 2, 0), None);
    assert_eq!(ClockOffset::estimate(1, 2, -5), None);
}

// ----- cache ---------------------------------------------------------------------

fn snapshot(titles: &[&str]) -> Snapshot {
    let mut s = Snapshot {
        host: HostInfo {
            hostname: "nugget".into(),
            now_ms: 1_700_000_000_000,
        },
        pass_ms: 2.5,
        ..Snapshot::default()
    };
    for t in titles {
        s.all_groups.push(api::GroupCount {
            name: (*t).to_string(),
            sessions: 1,
            archived: 0,
        });
    }
    s
}

fn fetched(s: Snapshot, sel: &GroupSelection) -> Fetched {
    Fetched {
        snapshot: s,
        groups: sel.clone(),
        call: Duration::from_millis(20),
        rtt: Duration::from_millis(18),
        clock: Some(ClockOffset::from_ms(-4200)),
        received_ms: 1_700_000_000_100,
    }
}

fn record(titles: &[&str]) -> CacheRecord {
    CacheRecord::new(&sel(), &fetched(snapshot(titles), &sel()))
}

#[test]
fn cache_files_are_read_only_for_this_format_and_these_groups() {
    let rec = record(&["a"]);
    let bytes = rec.encode();
    assert_eq!(CacheRecord::decode(&bytes, &sel()), Some(rec.clone()));
    // the same groups in another order, twice: the same choice
    let same = GroupSelection::Groups(vec!["herald".into(), "herald".into()]);
    assert!(CacheRecord::decode(&bytes, &same).is_some());
    let two = CacheRecord::new(
        &GroupSelection::Groups(vec!["b".into(), "a".into()]),
        &fetched(snapshot(&[]), &sel()),
    );
    assert!(
        CacheRecord::decode(
            &two.encode(),
            &GroupSelection::Groups(vec!["a".into(), "b".into()])
        )
        .is_some()
    );
    // other groups
    for other in [
        GroupSelection::All,
        GroupSelection::Nothing,
        GroupSelection::Groups(vec![]),
        GroupSelection::Groups(vec!["herald".into(), "".into()]),
    ] {
        assert_eq!(CacheRecord::decode(&bytes, &other), None, "{other:?}");
    }
    // another format, another snapshot format, garbage, empty
    let mut v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    for (ptr, val) in [
        ("/format", serde_json::json!(CACHE_FORMAT + 1)),
        ("/proto", serde_json::json!(api::PROTO + 1)),
        ("/snapshot/proto", serde_json::json!(api::PROTO + 1)),
        ("/format", serde_json::json!("1")),
        ("/snapshot/sessions", serde_json::json!("not a list")),
        ("/saved_ms", serde_json::json!("soon")),
    ] {
        let mut w = v.clone();
        *w.pointer_mut(ptr).unwrap() = val;
        assert_eq!(
            CacheRecord::decode(&serde_json::to_vec(&w).unwrap(), &sel()),
            None,
            "{ptr}"
        );
    }
    v.as_object_mut().unwrap().remove("snapshot");
    assert_eq!(
        CacheRecord::decode(&serde_json::to_vec(&v).unwrap(), &sel()),
        None
    );
    for junk in [&b""[..], b"{", b"null", b"[]", b"\xff\xfe", b"{}"] {
        assert_eq!(CacheRecord::decode(junk, &sel()), None, "{junk:?}");
    }
}

#[test]
fn cached_age_and_clock() {
    let rec = record(&["a"]);
    let c = rec.clone().cached(rec.saved_ms + 240_000);
    assert_eq!(c.age, Duration::from_secs(240));
    assert_eq!(c.clock, Some(ClockOffset::from_ms(-4200)));
    assert_eq!(c.snapshot, rec.snapshot);
    // saved "in the future" (the clock was set back): age 0
    assert_eq!(rec.clone().cached(rec.saved_ms - 5).age, Duration::ZERO);
    let mut no_clock = rec;
    no_clock.clock_ms = None;
    assert_eq!(no_clock.cached(0).clock, None);
}

#[test]
fn cache_written_when_changed_at_most_every_five_seconds() {
    let now = Instant::now();
    let mut w = CacheWriter::default();
    assert_eq!(w.deadline(), None);
    // the first one: at once
    let r = w.offer(record(&["a"]), now).unwrap();
    w.written(&r, now);
    // the same again (only the clock and pass time differ): nothing
    let mut same = record(&["a"]);
    same.snapshot.host.now_ms += 2000;
    same.snapshot.pass_ms = 9.0;
    assert_eq!(w.offer(same, now + Duration::from_secs(10)), None);
    assert_eq!(w.deadline(), None);
    // changed inside the gap: deferred until the gap ends
    let t1 = now + Duration::from_secs(1);
    assert_eq!(w.offer(record(&["a", "b"]), t1), None);
    assert_eq!(w.deadline(), Some(now + CACHE_MIN_GAP));
    assert_eq!(w.due(now + CACHE_MIN_GAP - Duration::from_millis(1)), None);
    // replaced by something newer before then
    assert_eq!(w.offer(record(&["a", "c"]), t1), None);
    let r = w.due(now + CACHE_MIN_GAP).unwrap();
    assert_eq!(r, record(&["a", "c"]));
    w.written(&r, now + CACHE_MIN_GAP);
    assert_eq!(w.deadline(), None);
    // changed and changed back inside the gap: nothing to write
    let t2 = now + CACHE_MIN_GAP + Duration::from_secs(1);
    assert_eq!(w.offer(record(&["z"]), t2), None);
    assert_eq!(w.offer(record(&["a", "c"]), t2), None);
    assert_eq!(w.deadline(), None);
    // exactly at the end of the gap: written at once
    let t3 = now + CACHE_MIN_GAP + CACHE_MIN_GAP;
    assert!(w.offer(record(&["q"]), t3).is_some());
    // a snapshot whose pass failed is never cached
    let mut bad = record(&["new"]);
    bad.snapshot.error = Some("database locked".into());
    let t4 = t3 + Duration::from_secs(60);
    assert_eq!(w.offer(bad, t4), None);
    assert_eq!(w.deadline(), None);
    // flushed when the worker stops, whatever the gap
    let mut w = CacheWriter::default();
    let r = w.offer(record(&["a"]), now).unwrap();
    w.written(&r, now);
    assert_eq!(w.offer(record(&["b"]), now), None);
    assert_eq!(w.flush(), Some(record(&["b"])));
    assert_eq!(w.flush(), None);
}

#[test]
fn panes_taken_at_another_moment_are_not_a_change() {
    let now = Instant::now();
    let panes = |at| {
        Some(crate::core::tmux::TmuxSnapshot {
            taken_at_ms: at,
            server_running: true,
            ..Default::default()
        })
    };
    let mut w = CacheWriter::default();
    let mut a = record(&["a"]);
    a.snapshot.panes = panes(1);
    let r = w.offer(a, now).unwrap();
    w.written(&r, now);
    let mut b = record(&["a"]);
    b.snapshot.panes = panes(2);
    assert_eq!(w.offer(b, now + Duration::from_secs(60)), None);
}

#[test]
fn cache_after_start_and_after_a_group_change() {
    let now = Instant::now();
    // what the file holds is not written again
    let on_disk = record(&["a"]).snapshot;
    let mut w = CacheWriter::new(Some(&on_disk));
    assert_eq!(w.offer(record(&["a"]), now), None);
    // a change is written at once (nothing was written yet)
    assert!(w.offer(record(&["b"]), now).is_some());
    // after a group change, the same snapshot counts as new
    let mut w = CacheWriter::new(Some(&on_disk));
    w.groups_changed();
    assert!(w.offer(record(&["a"]), now).is_some());
    // a deferred record for the old groups is dropped
    let mut w = CacheWriter::default();
    let r = w.offer(record(&["a"]), now).unwrap();
    w.written(&r, now);
    assert_eq!(w.offer(record(&["b"]), now), None);
    w.groups_changed();
    assert_eq!(w.deadline(), None);
    assert_eq!(w.flush(), None);
    // inside the gap the new groups' first snapshot waits for the gap
    assert_eq!(w.offer(record(&["c"]), now), None);
    assert!(w.due(now + CACHE_MIN_GAP).is_some());
}

// ----- the preview answer ------------------------------------------------------------

fn out(stdout: &str, stderr: &str, code: i32) -> Output {
    Output {
        stdout: stdout.into(),
        stderr: stderr.into(),
        code: Some(code),
    }
}

#[test]
fn session_output_is_read_from_its_json_answer() {
    let json = "{\n  \"id\": \"abc\",\n  \"title\": \"t\",\n  \"lines\": [\n    \"\\u001b[1mbold\\u001b[0m\",\n    \"\",\n    \"{ not json\"\n  ]\n}\n";
    let want = "\u{1b}[1mbold\u{1b}[0m\n\n{ not json";
    assert_eq!(parse_output(&host(), &out(json, "", 0)).unwrap(), want);
    // a chatty login shell before it, even one that prints braces
    let noisy = format!("Welcome!\n{{ hello }}\n{{\n{json}");
    assert_eq!(parse_output(&host(), &out(&noisy, "", 0)).unwrap(), want);
    // nothing at all
    let empty = "{\"id\":\"abc\",\"title\":\"t\",\"lines\":[]}\n";
    assert_eq!(parse_output(&host(), &out(empty, "", 0)).unwrap(), "");
    // what went wrong
    let e = parse_output(&host(), &out("", "sh: agent-swarm: not found", 127)).unwrap_err();
    assert!(matches!(e, SshError::RemoteMissing { .. }), "{e:?}");
    let e = parse_output(&host(), &out("", "error: no session matches 'x'", 1)).unwrap_err();
    assert!(
        matches!(&e, SshError::Failed { code: Some(1), stderr, .. } if stderr.contains("no session matches")),
        "{e:?}"
    );
    let e = parse_output(&host(), &out("", "Permission denied (publickey).", 255)).unwrap_err();
    assert!(matches!(e, SshError::AuthFailed { .. }), "{e:?}");
    let e = parse_output(&host(), &out("hello\n", "", 0)).unwrap_err();
    assert!(matches!(e, SshError::Protocol { .. }), "{e:?}");
    let e = parse_output(&host(), &out("{\"other\":1}\n", "", 0)).unwrap_err();
    assert!(matches!(e, SshError::Protocol { .. }), "{e:?}");
}

// ----- review fixes ---------------------------------------------------------------

/// A private runtime dir directly under /tmp (short: socket paths).
fn short_dir() -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let d = tempfile::Builder::new()
        .prefix("as-h")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    d
}

/// `sh` single quoting.
fn q(p: &std::path::Path) -> String {
    format!("'{}'", p.to_string_lossy().replace('\'', "'\\''"))
}

/// Write an executable `sh` script and wait until it can be run (ETXTBSY
/// while another test thread forks; see `write_script` in the ssh tests).
fn write_script(path: &std::path::Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    let text = format!("#!/bin/sh\n[ \"$1\" = \"--probe\" ] && exit 0\n{body}");
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    for _ in 0..200 {
        match std::process::Command::new(path)
            .arg("--probe")
            .stdin(std::process::Stdio::null())
            .output()
        {
            Ok(o) if o.status.success() => return,
            Ok(o) => panic!("probe of {} failed: {o:?}", path.display()),
            Err(e) if e.raw_os_error() == Some(26) => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => panic!("probe of {}: {e}", path.display()),
        }
    }
    panic!("could not execute {}", path.display());
}

fn ssh_config(binary: &str) -> crate::core::config::SshConfig {
    crate::core::config::SshConfig {
        binary: binary.into(),
        args: vec![],
        command_timeout_ms: 5_000,
        connect_timeout_ms: 5_000,
        idle_exit_s: 60,
        // (these scripts answer single calls)
        channel: false,
    }
}

fn spec(name: &str) -> HostSpec {
    HostSpec {
        remote: Remote {
            name: name.into(),
            dest: name.into(),
            bin: "agent-swarm".into(),
        },
        groups: sel(),
        connect: ConnectMode::Manual,
        interval: INTERVAL,
        cache_file: None,
    }
}

/// H1: a turn message that waited in the channel while the turn was
/// passed on starts no connect: B's channel holds a disconnect, a connect
/// (a "reconnect" from code) and then the turn A passed to it.
#[test]
fn a_late_turn_message_starts_no_second_connect() {
    let rt = short_dir();
    let calls = rt.path().join("calls");
    let fake = rt.path().join("fake-ssh");
    write_script(
        &fake,
        &format!("printf '%s\\n' \"$*\" >> {}\nexit 1\n", q(&calls)),
    );
    let ssh = Ssh::new(&ssh_config(&fake.to_string_lossy()), rt.path());
    let (senders, receivers): (Vec<_>, Vec<_>) = (0..3).map(|_| mpsc::channel()).unzip();
    let mut receivers = receivers.into_iter();
    let _rx_a = receivers.next().unwrap();
    let rx_b = receivers.next().unwrap();
    let rx_c = receivers.next().unwrap();
    // A holds the turn, B and C wait for it
    let mut turns = Turns::default();
    assert!(turns.request(0));
    assert!(!turns.request(1));
    assert!(!turns.request(2));
    let shared = Arc::new(Shared {
        turns: Mutex::new(turns),
        wake: senders,
        stop: Arc::new(AtomicBool::new(false)),
    });
    let mut b = Worker::new(
        1,
        spec("b"),
        ssh,
        Arc::clone(&shared),
        Arc::new(|_| {}),
        rx_b,
        KEEPALIVE,
    );
    b.machine = in_state(HostState::Waiting, Instant::now());
    // the consumer reconnects B from code
    shared.wake[1]
        .send(Msg::Cmd(HostCmd::Disconnect, Instant::now()))
        .unwrap();
    shared.wake[1]
        .send(Msg::Cmd(HostCmd::Connect, Instant::now()))
        .unwrap();
    // A is done: B has the turn, and its message comes after the two
    shared.release(0);
    while let Ok(m) = b.rx.try_recv() {
        b.handle(m);
    }
    let log = std::fs::read_to_string(&calls).unwrap_or_default();
    assert!(
        !log.contains("ControlMaster=yes"),
        "an opener for B while C has the turn: {log}"
    );
    // C has the turn (and was told), B waits behind it
    assert_eq!(shared.turns().holder(), Some(2));
    assert_eq!(shared.turns().waiting(), [1]);
    assert_eq!(b.machine.state(), &HostState::Waiting);
    assert!(matches!(rx_c.try_recv(), Ok(Msg::Turn)));
}

/// H5: a callback that blocks for ever does not hold up `stop` beyond its
/// limit; the worker is left behind.
#[test]
fn stop_returns_while_a_callback_blocks() {
    // nothing runs ssh: no socket file, so the check at start is a file
    // lookup ("not connected"), and the binary does not exist
    let ssh = Ssh::new(
        &ssh_config("/nonexistent/ssh"),
        std::path::Path::new("/nonexistent-as-h/rt"),
    );
    let (block_tx, block_rx) = mpsc::sync_channel::<HostEvent>(0);
    let entered = Arc::new(AtomicBool::new(false));
    let inside = Arc::clone(&entered);
    let block_tx = Mutex::new(block_tx);
    let hosts = Hosts::start_with(ssh, vec![spec("b")], KEEPALIVE, move |e| {
        inside.store(true, Ordering::SeqCst);
        // nobody receives: blocks until the receiver is dropped
        let _ = block_tx.lock().unwrap().send(e);
    })
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !entered.load(Ordering::SeqCst) {
        assert!(Instant::now() < deadline, "the callback was never called");
        std::thread::sleep(Duration::from_millis(10));
    }
    let (done_tx, done_rx) = mpsc::channel();
    let start = Instant::now();
    std::thread::spawn(move || {
        hosts.stop();
        let _ = done_tx.send(());
    });
    let r = done_rx.recv_timeout(Duration::from_secs(5));
    let took = start.elapsed();
    // let the worker go (it ends: the stop flag is set)
    drop(block_rx);
    assert!(r.is_ok(), "stop still waits after {took:?}");
    assert!(took < Duration::from_secs(5), "{took:?}");
}

/// H7: the cache's time is the last contact, not the last change.
#[test]
fn the_cache_keeps_the_time_of_the_last_contact() {
    let now = Instant::now();
    let first = record(&["a"]);
    let at = |ms: i64| {
        let mut r = record(&["a"]);
        r.saved_ms += ms;
        r
    };
    let mut w = CacheWriter::default();
    let r = w.offer(first.clone(), now).unwrap();
    w.written(&r, now);
    // the same answer a minute later: nothing now, but at stop the newest
    // record is written (its time is newer than the file's)
    let later = at(60_000);
    assert_eq!(w.offer(later.clone(), now + Duration::from_secs(61)), None);
    assert_eq!(w.deadline(), None);
    assert_eq!(w.flush(), Some(later));
    assert_eq!(w.flush(), None);
    // while running: an unchanged answer refreshes a file older than 5 min
    let mut w = CacheWriter::default();
    let r = w.offer(first.clone(), now).unwrap();
    w.written(&r, now);
    let t = now + Duration::from_secs(300);
    assert_eq!(w.offer(at(300_000 - 1), t), None);
    let old = at(300_000);
    assert_eq!(w.offer(old.clone(), t), Some(old.clone()));
    w.written(&old, t);
    // nothing newer than the file at stop: nothing to write
    assert_eq!(w.flush(), None);
    // the file read at start counts with its own time
    let mut w = CacheWriter::default();
    w.loaded(&first);
    assert_eq!(w.offer(at(1000), now), None);
    assert_eq!(w.offer(at(300_000), now), Some(at(300_000)));
}

/// H8: a write that failed is tried again after the gap, also when the
/// content does not change.
#[test]
fn a_failed_cache_write_is_tried_again_after_the_gap() {
    let now = Instant::now();
    let mut w = CacheWriter::default();
    let r = w.offer(record(&["a"]), now).unwrap();
    w.failed(&r, now);
    assert_eq!(w.deadline(), Some(now + CACHE_MIN_GAP));
    // the same answer again: still due, not before the gap
    assert_eq!(w.offer(record(&["a"]), now + Duration::from_secs(1)), None);
    assert_eq!(w.due(now + CACHE_MIN_GAP - Duration::from_millis(1)), None);
    let again = w.due(now + CACHE_MIN_GAP).unwrap();
    assert_eq!(again, record(&["a"]));
    w.written(&again, now + CACHE_MIN_GAP);
    assert_eq!(w.deadline(), None);
    assert_eq!(w.flush(), None);
    // failed at stop too: the flush still has it
    let mut w = CacheWriter::default();
    let r = w.offer(record(&["b"]), now).unwrap();
    w.failed(&r, now);
    assert_eq!(w.flush(), Some(record(&["b"])));
}

/// H10: at most one write a minute (settable), nothing over 8 MiB.
#[test]
fn cache_writes_at_most_once_a_minute_and_not_over_8_mib() {
    assert_eq!(CACHE_MIN_GAP, Duration::from_secs(60));
    let now = Instant::now();
    let mut w = CacheWriter::default();
    let r = w.offer(record(&["a"]), now).unwrap();
    w.written(&r, now);
    assert_eq!(w.offer(record(&["b"]), now + Duration::from_secs(59)), None);
    assert_eq!(w.deadline(), Some(now + Duration::from_secs(60)));
    // a shorter gap (tests)
    let gap = Duration::from_millis(300);
    let mut w = CacheWriter::default().with_gap(gap);
    let r = w.offer(record(&["a"]), now).unwrap();
    w.written(&r, now);
    assert_eq!(
        w.offer(record(&["b"]), now + gap - Duration::from_millis(1)),
        None
    );
    assert_eq!(w.deadline(), Some(now + gap));
    assert!(w.offer(record(&["c"]), now + gap).is_some());
    // the size limit, at its boundary
    let small = record(&["a"]);
    assert!(small.encode_limited().is_ok());
    let base = small.encode().len();
    let limit = 8 << 20;
    let mut at_limit = record(&["a"]);
    at_limit.snapshot.all_groups[0].name = "x".repeat(limit - base + 1);
    assert_eq!(at_limit.encode().len(), limit);
    assert_eq!(at_limit.encode_limited().map(|b| b.len()), Ok(limit));
    let mut over = at_limit.clone();
    over.snapshot.all_groups[0].name.push('x');
    assert_eq!(over.encode_limited(), Err(limit + 1));
}

/// W1: a gap of zero does not make a failing write spin: after a write or
/// a failed write the next one waits at least a short floor.
#[test]
fn a_zero_cache_gap_still_pauses_after_a_failed_write() {
    let t0 = Instant::now();
    let mut w = CacheWriter::default().with_gap(Duration::ZERO);
    let r = w.offer(record(&["a"]), t0).unwrap();
    w.written(&r, t0);
    let t1 = t0 + Duration::from_secs(1);
    let r = w.offer(record(&["b"]), t1).unwrap();
    w.failed(&r, t1);
    let next = w.deadline().unwrap();
    assert!(
        next >= t1 + Duration::from_millis(100),
        "the next try {:?} after the failure",
        next - t1
    );
    assert_eq!(w.due(t1), None);
    assert_eq!(w.due(next), Some(record(&["b"])));
}

/// H9: the other machine takes its clock at the end of its pass.
#[test]
fn the_clock_offset_leaves_out_the_other_machines_pass() {
    // equal clocks: a 6 s call, 5 s of it the pass, which ends half a
    // second before the answer arrives
    let c = ClockOffset::estimate_with_pass(1_000_000, 1_006_000, 1_005_500, 5000.0).unwrap();
    assert!(c.offset_ms.abs() <= 1, "{c:?}");
    assert!(!c.applied);
    // a remote clock 3 s ahead, the same call
    let c = ClockOffset::estimate_with_pass(1_000_000, 1_006_000, 1_008_500, 5000.0).unwrap();
    assert_eq!(c.offset_ms, 3000);
    // pass times that cannot be: below 0, not a number, longer than the call
    let plain = ClockOffset::estimate(1_000_000, 1_000_100, 1_000_050);
    for p in [-5.0, f64::NAN, f64::NEG_INFINITY, 0.0] {
        assert_eq!(
            ClockOffset::estimate_with_pass(1_000_000, 1_000_100, 1_000_050, p),
            plain,
            "{p}"
        );
    }
    for p in [100.0, 10_000.0, f64::INFINITY] {
        let c = ClockOffset::estimate_with_pass(1_000_000, 1_000_100, 1_000_100, p).unwrap();
        assert_eq!(c.offset_ms, 0, "{p}");
    }
    // this machine's clock stepped back during the call: the round trip is
    // its size
    let c = ClockOffset::estimate_with_pass(1_000_100, 1_000_000, 1_000_100, 100.0).unwrap();
    assert_eq!(c.offset_ms, 0);
    // no clock in the answer
    assert_eq!(ClockOffset::estimate_with_pass(1, 2, 0, 1.0), None);
    // far off without overflow
    let c = ClockOffset::estimate_with_pass(i64::MIN + 1, i64::MAX, i64::MAX, 1e300).unwrap();
    assert_eq!(c.offset_ms, 0);
    let c = ClockOffset::estimate_with_pass(i64::MAX, i64::MAX, 1, 1e300).unwrap();
    assert_eq!(c.offset_ms, 1 - i64::MAX);
}

/// H13: temporary files of interrupted cache writes are removed at start,
/// only those of this file and only when older than 10 minutes.
#[test]
fn old_temp_files_of_interrupted_cache_writes_are_removed() {
    use std::time::SystemTime;
    let dir = tempfile::tempdir().unwrap();
    let hosts = dir.path().join("hosts");
    std::fs::create_dir_all(&hosts).unwrap();
    let file = hosts.join("nugget.json");
    let now = SystemTime::now();
    let make = |name: &str, age: Duration| {
        let p = hosts.join(name);
        let f = std::fs::File::create(&p).unwrap();
        f.set_modified(now - age).unwrap();
        p
    };
    let old = make(".nugget.json.tmp-1-2-3", Duration::from_secs(601));
    let young = make(".nugget.json.tmp-4-5-6", Duration::from_secs(599));
    let other = make(".other.json.tmp-1-2-3", Duration::from_secs(3600));
    let cache = make("nugget.json", Duration::from_secs(3600));
    let similar = make(".nugget.json.tmpx", Duration::from_secs(3600));
    let sub = hosts.join(".nugget.json.tmp-dir");
    std::fs::create_dir(&sub).unwrap();
    remove_old_temp_files(&file, now);
    assert!(!old.exists());
    for p in [&young, &other, &cache, &similar, &sub] {
        assert!(p.exists(), "{}", p.display());
    }
    // no directory: nothing happens
    remove_old_temp_files(&dir.path().join("none/x.json"), now);
}

/// H11: a stale socket file found while closed is removed; when that does
/// not happen, the next look comes after `RETRY_SLOW`, not one interval.
#[test]
fn a_stale_socket_found_while_closed_is_removed() {
    let now = Instant::now();
    let t = now + Duration::from_secs(1);
    // at start: a manual machine removes it; an auto one connects (the
    // connect removes it under the lock)
    let mut m = machine();
    let fx = m.start(Ok(Check::Stale), false, now);
    assert_eq!(
        fx,
        [Effect::Report(HostState::NotConnected), Effect::RemoveStale]
    );
    let mut m = machine();
    assert!(
        !m.start(Ok(Check::Stale), true, now)
            .contains(&Effect::RemoveStale)
    );
    for s in every_state() {
        let mut m = in_state(s.clone(), now);
        let fx = m.checked(Ok(Check::Stale), t);
        assert_eq!(
            fx.contains(&Effect::RemoveStale),
            s.closed(),
            "{s:?}: {fx:?}"
        );
        for r in [Ok(Check::Open), Ok(Check::Closed)] {
            let mut m = in_state(s.clone(), now);
            assert!(!m.checked(r, t).contains(&Effect::RemoveStale));
        }
    }
    let err = SshError::Runtime("removing x: permission denied".into());
    for s in [HostState::NotConnected, HostState::Lost, failed(false)] {
        // removed: the next look after one interval
        let mut m = in_state(s.clone(), now);
        m.checked(Ok(Check::Stale), t);
        assert!(m.stale_removed(Ok(Check::Closed), t).is_empty());
        assert_eq!(m.deadline(), Some(t + INTERVAL));
        assert_eq!(m.state(), &s);
        // busy (a connect of another process holds the lock; it may be
        // about to open the connection): the next look after one interval
        let mut m = in_state(s.clone(), now);
        m.checked(Ok(Check::Stale), t);
        let fx = m.stale_removed(Ok(Check::Stale), t);
        never_connects(&fx);
        assert!(fx.is_empty());
        assert_eq!(m.deadline(), Some(t + INTERVAL), "{s:?} busy");
        assert_eq!(m.state(), &s);
        // failed (a file that cannot be removed): after RETRY_SLOW
        let mut m = in_state(s.clone(), now);
        m.checked(Ok(Check::Stale), t);
        let fx = m.stale_removed(Err(&err), t);
        never_connects(&fx);
        assert!(fx.is_empty());
        assert_eq!(m.deadline(), Some(t + RETRY_SLOW), "{s:?} failed");
        assert_eq!(m.due(t + RETRY_SLOW - Duration::from_millis(1)), None);
        // a connection appeared meanwhile: used
        let mut m = in_state(s.clone(), now);
        let fx = m.stale_removed(Ok(Check::Open), t);
        assert_eq!(reports(&fx), [HostState::Connected]);
        assert_eq!(m.due(t), Some(Work::Fetch));
    }
    // a long interval is not shortened
    let mut m = Machine::new(sel(), Duration::from_secs(60), KEEPALIVE);
    m.start(Ok(Check::Closed), false, now);
    m.stale_removed(Ok(Check::Stale), t);
    assert_eq!(m.deadline(), Some(t + Duration::from_secs(60)));
    // outside a closed state: nothing
    for s in [
        HostState::Waiting,
        HostState::Connecting,
        HostState::Connected,
    ] {
        let mut m = in_state(s.clone(), now);
        let before = m.deadline();
        assert!(m.stale_removed(Ok(Check::Open), t).is_empty());
        assert_eq!(m.deadline(), before);
        assert_eq!(m.state(), &s);
    }
}

/// H1 under threads: a disconnect and a connect sent while the turn moves
/// on never give two openers at once (the turns stay consistent).
#[test]
fn turn_messages_count_only_for_the_holder() {
    let (senders, receivers): (Vec<_>, Vec<_>) = (0..2).map(|_| mpsc::channel()).unzip();
    let shared = Arc::new(Shared {
        turns: Mutex::new(Turns::default()),
        wake: senders,
        stop: Arc::new(AtomicBool::new(false)),
    });
    let ssh = Ssh::new(
        &ssh_config("/nonexistent/ssh"),
        std::path::Path::new("/nonexistent-as-h/rt"),
    );
    let mut rx = receivers.into_iter();
    let mut w0 = Worker::new(
        0,
        spec("a"),
        ssh.clone(),
        Arc::clone(&shared),
        Arc::new(|_| {}),
        rx.next().unwrap(),
        KEEPALIVE,
    );
    let mut w1 = Worker::new(
        1,
        spec("b"),
        ssh,
        Arc::clone(&shared),
        Arc::new(|_| {}),
        rx.next().unwrap(),
        KEEPALIVE,
    );
    // b waits behind a, which holds the turn
    assert!(shared.turns().request(0));
    w1.machine = in_state(HostState::Waiting, Instant::now());
    assert!(!shared.turns().request(1));
    // a turn message for b while a still holds the turn: ignored
    shared.wake[1].send(Msg::Turn).unwrap();
    while let Ok(m) = w1.rx.try_recv() {
        w1.handle(m);
    }
    assert_eq!(w1.machine.state(), &HostState::Waiting);
    assert_eq!(shared.turns().holder(), Some(0));
    assert_eq!(shared.turns().waiting(), [1]);
    // a gives it up: b is told and acts on it (its connect fails here: no
    // ssh binary), then gives it back
    w0.machine = in_state(HostState::Connected, Instant::now());
    shared.release(0);
    while let Ok(m) = w1.rx.try_recv() {
        w1.handle(m);
    }
    assert!(
        matches!(w1.machine.state(), HostState::Failed(_)),
        "{:?}",
        w1.machine.state()
    );
    assert_eq!(*shared.turns(), Turns::default());
    assert!(w0.rx.try_recv().is_err());
}

/// H15: a turn granted while the consumer is suspended (an attach has the
/// terminal) starts no login: the turn goes back, the machine keeps
/// waiting, and asks again when the consumer is back.
#[test]
fn a_turn_while_suspended_is_given_back_and_asked_for_again() {
    let now = Instant::now();
    let mut m = in_state(HostState::NotConnected, now);
    assert_eq!(
        m.command(HostCmd::Connect, now),
        [Effect::Report(HostState::Waiting), Effect::RequestTurn]
    );
    assert!(m.command(HostCmd::Suspended(true), now).is_empty());
    let fx = m.turn(now);
    assert_eq!(fx, [Effect::ReleaseTurn]);
    assert_eq!(m.state(), &HostState::Waiting);
    // again while suspended: the same
    assert_eq!(m.turn(now), [Effect::ReleaseTurn]);
    assert_eq!(
        m.command(HostCmd::Suspended(false), now),
        [Effect::RequestTurn]
    );
    assert_eq!(
        m.turn(now),
        [Effect::Report(HostState::Connecting), Effect::Connect]
    );
    // back without a turn having come: nothing to ask again
    let mut m = in_state(HostState::NotConnected, now);
    m.command(HostCmd::Connect, now);
    m.command(HostCmd::Suspended(true), now);
    assert!(m.command(HostCmd::Suspended(false), now).is_empty());
    // the connect given up meanwhile: nothing asked on return
    let mut m = in_state(HostState::NotConnected, now);
    m.command(HostCmd::Connect, now);
    m.command(HostCmd::Suspended(true), now);
    m.turn(now);
    m.command(HostCmd::Disconnect, now);
    assert!(m.command(HostCmd::Suspended(false), now).is_empty());
    assert_eq!(m.state(), &HostState::NotConnected);
    // a connect already running when the suspension starts is left alone
    let mut m = in_state(HostState::Connecting, now);
    assert!(m.command(HostCmd::Suspended(true), now).is_empty());
    assert_eq!(
        m.connected(Ok(()), now),
        [Effect::ReleaseTurn, Effect::Report(HostState::Connected)]
    );
}

/// H15, the two orders of a turn and a suspension that come together: a
/// turn handled first starts the connect, which the suspension leaves
/// alone; a suspension handled first gives the turn back, and it is asked
/// for again on return.
#[test]
fn a_turn_and_a_suspension_in_either_order() {
    let now = Instant::now();
    // the turn first: the connect starts and runs to its end
    let mut m = in_state(HostState::NotConnected, now);
    m.command(HostCmd::Connect, now);
    assert_eq!(
        m.turn(now),
        [Effect::Report(HostState::Connecting), Effect::Connect]
    );
    assert!(m.command(HostCmd::Suspended(true), now).is_empty());
    assert_eq!(m.state(), &HostState::Connecting);
    assert_eq!(m.deadline(), None, "nothing timed cancels it");
    assert_eq!(
        m.connected(Ok(()), now),
        [Effect::ReleaseTurn, Effect::Report(HostState::Connected)]
    );
    // connected while suspended: kept alive, no fetch until the return
    assert_eq!(m.due(now), None);
    assert_eq!(m.due(now + KEEPALIVE), Some(Work::Check));
    assert!(m.command(HostCmd::Suspended(false), now).is_empty());
    assert_eq!(m.due(now), Some(Work::Fetch));
    // a connect that fails while suspended is reported, never retried
    let mut m = in_state(HostState::NotConnected, now);
    m.command(HostCmd::Connect, now);
    m.turn(now);
    m.command(HostCmd::Suspended(true), now);
    let e = SshError::Timeout {
        host: "nugget".into(),
        op: "connect",
        ms: 30_000,
    };
    let fx = m.connected(Err(&e), now);
    assert_eq!(fx[0], Effect::ReleaseTurn);
    never_connects(&fx);
    never_connects(&m.command(HostCmd::Suspended(false), now));

    // the suspension first: the turn goes back, the machine keeps waiting
    let mut m = in_state(HostState::NotConnected, now);
    m.command(HostCmd::Connect, now);
    assert!(m.command(HostCmd::Suspended(true), now).is_empty());
    assert_eq!(m.turn(now), [Effect::ReleaseTurn]);
    assert_eq!(m.state(), &HostState::Waiting);
    assert_eq!(
        m.command(HostCmd::Suspended(false), now),
        [Effect::RequestTurn]
    );
    // asked once: a second return without a new turn asks nothing
    assert!(m.command(HostCmd::Suspended(true), now).is_empty());
    assert!(m.command(HostCmd::Suspended(false), now).is_empty());
    assert_eq!(
        m.turn(now),
        [Effect::Report(HostState::Connecting), Effect::Connect]
    );
}

/// H15 in the shell: a suspended worker that is given the turn passes it
/// on at once (it never stays the holder), and takes it again on return.
#[test]
fn a_suspended_worker_never_keeps_the_turn() {
    let (senders, receivers): (Vec<_>, Vec<_>) = (0..2).map(|_| mpsc::channel()).unzip();
    let shared = Arc::new(Shared {
        turns: Mutex::new(Turns::default()),
        wake: senders,
        stop: Arc::new(AtomicBool::new(false)),
    });
    let ssh = Ssh::new(
        &ssh_config("/nonexistent/ssh"),
        std::path::Path::new("/nonexistent-as-h/rt"),
    );
    let mut rx = receivers.into_iter();
    let _rx_a = rx.next().unwrap();
    let mut w = Worker::new(
        1,
        spec("b"),
        ssh,
        Arc::clone(&shared),
        Arc::new(|_| {}),
        rx.next().unwrap(),
        KEEPALIVE,
    );
    // a (0) is connecting; b asks, waits behind it, then is suspended
    assert!(shared.turns().request(0));
    w.handle(Msg::Cmd(HostCmd::Connect, Instant::now()));
    assert_eq!(shared.turns().waiting(), [1]);
    w.handle(Msg::Cmd(HostCmd::Suspended(true), Instant::now()));
    // a is done: b is told, and gives the turn back at once
    shared.release(0);
    while let Ok(m) = w.rx.try_recv() {
        w.handle(m);
    }
    assert_eq!(*shared.turns(), Turns::default());
    assert_eq!(w.machine.state(), &HostState::Waiting);
    // back: it asks again and (nobody else waiting) connects at once (and
    // fails here: no ssh binary), then lets go
    w.handle(Msg::Cmd(HostCmd::Suspended(false), Instant::now()));
    assert!(
        matches!(w.machine.state(), HostState::Failed(_)),
        "{:?}",
        w.machine.state()
    );
    assert_eq!(*shared.turns(), Turns::default());
}

/// H16: "that session is not running there" is its own error, found in
/// the last line of stderr before any text is cut.
#[test]
fn a_session_not_running_there_is_its_own_error() {
    let line = "agent-swarm: session 'getaway' is not running";
    let noise = "x".repeat(3000);
    for stderr in [
        line.to_string(),
        format!("{noise}\n{line}"),
        format!("motd\n{noise}\n{line}\n\n"),
    ] {
        let e = parse_output(&host(), &out("", &stderr, 1)).unwrap_err();
        assert!(
            matches!(&e, SshError::NotRunning { host, session } if host == "nugget" && session == "getaway"),
            "{e:?}"
        );
        assert_eq!(Problem::of(&e), Problem::Error);
    }
    // a title with a quote and control characters (made safe)
    let e = parse_output(
        &host(),
        &out(
            "",
            "agent-swarm: session 'it's \u{1b}[2J' is not running",
            1,
        ),
    )
    .unwrap_err();
    assert!(
        matches!(&e, SshError::NotRunning { session, .. } if session.starts_with("it's ") && !session.contains('\u{1b}')),
        "{e:?}"
    );
    // anything else stays what it was: other text last, success, another
    // exit status (127 is the missing program)
    for (stderr, code) in [
        (format!("{line}\nsomething else"), 1),
        (
            "agent-swarm: session 'getaway' is not running here".to_string(),
            1,
        ),
        ("agent-swarm: no session matches 'x'".to_string(), 1),
    ] {
        let e = parse_output(&host(), &out("", &stderr, code)).unwrap_err();
        assert!(matches!(e, SshError::Failed { .. }), "{stderr}: {e:?}");
    }
    let e = parse_output(&host(), &out("", line, 127)).unwrap_err();
    assert!(matches!(e, SshError::RemoteMissing { .. }), "{e:?}");
}

// ----- boundaries and concurrent use ---------------------------------------------

/// Timed work is due at its deadline exactly, not a moment before.
#[test]
fn work_is_due_at_its_deadline_exactly() {
    let now = Instant::now();
    let tick = Duration::from_nanos(1);
    // connected: the next fetch
    let mut m = in_state(HostState::Connected, now);
    m.fetched(Ok(()), now);
    let d = m.deadline().unwrap();
    assert_eq!(d, now + INTERVAL);
    assert_eq!(m.due(d - tick), None);
    assert_eq!(m.due(d), Some(Work::Fetch));
    // suspended: the keep-alive, the fetch is not counted
    m.command(HostCmd::Suspended(true), now);
    let d = m.deadline().unwrap();
    assert_eq!(d, now + KEEPALIVE);
    assert_eq!(m.due(d - tick), None);
    assert_eq!(m.due(d), Some(Work::Check));
    // a fetch and a check due at the same instant: the fetch first
    let mut m = in_state(HostState::Connected, now);
    m.next_fetch = Some(now + KEEPALIVE);
    assert_eq!(m.deadline(), Some(now + KEEPALIVE));
    assert_eq!(m.due(now + KEEPALIVE), Some(Work::Fetch));
    // closed: the look for a connection
    let m = in_state(HostState::Lost, now);
    assert_eq!(m.due(now + INTERVAL - tick), None);
    assert_eq!(m.due(now + INTERVAL), Some(Work::Check));
}

/// The machine fails at exactly `SOFT_FAILURE_LIMIT` soft failures in a
/// row, not one before; the count does not wrap.
#[test]
fn soft_failures_end_connected_at_exactly_the_limit() {
    let now = Instant::now();
    let e = SshError::failed("nugget", Some(1), "boom");
    let mut m = in_state(HostState::Connected, now);
    for i in 1..SOFT_FAILURE_LIMIT {
        let fx = m.fetched(Err(&e), now);
        assert!(reports(&fx).is_empty(), "{i}");
        assert_eq!(m.state(), &HostState::Connected);
    }
    let fx = m.fetched(Err(&e), now);
    assert!(fx.contains(&Effect::FetchFailed {
        error: e.to_string(),
        consecutive: SOFT_FAILURE_LIMIT,
        log: false
    }));
    assert_eq!(reports(&fx), [HostState::Failed(Failure::new(&e, true))]);
    // the count saturates instead of wrapping (which would log again)
    m.soft_failures = u32::MAX;
    let fx = m.fetched(Err(&e), now + FAIL_LOG_GAP);
    assert!(
        fx.contains(&Effect::FetchFailed {
            error: e.to_string(),
            consecutive: u32::MAX,
            log: false
        }),
        "{fx:?}"
    );
}

/// A write skipped because the record is too large: nothing is due, and
/// the next record that fits waits for the gap like after a write.
#[test]
fn a_skipped_cache_write_waits_for_the_gap() {
    let now = Instant::now();
    let mut w = CacheWriter::default();
    let r = w.offer(record(&["a"]), now).unwrap();
    w.skipped(now);
    assert_eq!(w.deadline(), None, "nothing due after a skip");
    assert_eq!(w.flush(), Some(r), "the newest record is still flushed");
    let mut w = CacheWriter::default();
    w.offer(record(&["a"]), now).unwrap();
    w.skipped(now);
    // a fitting record inside the gap: due when it ends
    let t = now + Duration::from_secs(1);
    assert_eq!(w.offer(record(&["b"]), t), None);
    assert_eq!(w.deadline(), Some(now + CACHE_MIN_GAP));
    assert_eq!(w.due(now + CACHE_MIN_GAP), Some(record(&["b"])));
    // skipped while a record was due: no longer due
    let mut w = CacheWriter::default();
    let r = w.offer(record(&["a"]), now).unwrap();
    w.written(&r, now);
    assert_eq!(w.offer(record(&["b"]), t), None);
    assert!(w.deadline().is_some());
    w.skipped(t);
    assert_eq!(w.deadline(), None);
}

/// A cache file cut off anywhere is no record (never an error, never a
/// part of one).
#[test]
fn a_cache_file_cut_off_anywhere_is_not_read() {
    let bytes = record(&["a", "b"]).encode();
    for n in 0..bytes.len() {
        assert_eq!(CacheRecord::decode(&bytes[..n], &sel()), None, "{n}");
    }
    assert!(CacheRecord::decode(&bytes, &sel()).is_some());
    // trailing garbage after a whole record: not read either
    let mut more = bytes.clone();
    more.extend_from_slice(b"{\"format\":1}");
    assert_eq!(CacheRecord::decode(&more, &sel()), None);
    // trailing white space is fine
    let mut nl = bytes;
    nl.push(b'\n');
    assert!(CacheRecord::decode(&nl, &sel()).is_some());
}

/// Two writers of one cache file (two agent-swarms on one machine) and a
/// reader at the same time: the reader always finds one whole record.
#[test]
fn two_cache_writers_never_leave_a_mixed_file() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("hosts").join("nugget.json");
    let a = record(&["a"]);
    let mut b = record(&["b"]);
    b.snapshot.all_groups[0].name = "b".repeat(64 << 10);
    util::write_atomic(&file, &a.encode()).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let writers: Vec<_> = [a.clone(), b.clone()]
        .into_iter()
        .map(|rec| {
            let (file, stop) = (file.clone(), Arc::clone(&stop));
            std::thread::spawn(move || {
                let bytes = rec.encode();
                let mut n = 0;
                while !stop.load(Ordering::SeqCst) || n < 20 {
                    util::write_atomic(&file, &bytes).unwrap();
                    n += 1;
                }
            })
        })
        .collect();
    let (mut seen_a, mut seen_b) = (false, false);
    for _ in 0..500 {
        let bytes = std::fs::read(&file).unwrap();
        let rec = CacheRecord::decode(&bytes, &sel()).expect("a mixed or cut file");
        seen_a |= rec == a;
        seen_b |= rec == b;
        assert!(rec == a || rec == b);
    }
    stop.store(true, Ordering::SeqCst);
    for w in writers {
        w.join().unwrap();
    }
    assert!(seen_a || seen_b);
    // no temporary file is left behind
    let left: Vec<_> = std::fs::read_dir(file.parent().unwrap())
        .unwrap()
        .flatten()
        .map(|e| e.file_name())
        .collect();
    assert_eq!(left, [std::ffi::OsString::from("nugget.json")]);
}

/// Many machines asking for the turn from their own threads, again and
/// again, some of them dying while they hold it (their guard gives it
/// back): never two holders, no turn lost, none given to a machine that
/// did not ask, and at the end nobody holds or waits.
#[test]
fn turns_from_many_threads_survive_a_worker_dying_with_the_turn() {
    let n = 6;
    let rounds = 20;
    let (senders, receivers): (Vec<_>, Vec<_>) = (0..n).map(|_| mpsc::channel()).unzip();
    let shared = Arc::new(Shared {
        turns: Mutex::new(Turns::default()),
        wake: senders,
        stop: Arc::new(AtomicBool::new(false)),
    });
    let active = Arc::new(AtomicUsize::new(0));
    let granted = Arc::new(AtomicUsize::new(0));
    let threads: Vec<_> = receivers
        .into_iter()
        .enumerate()
        .map(|(i, rx)| {
            let (shared, active, granted) = (shared.clone(), active.clone(), granted.clone());
            std::thread::spawn(move || {
                for round in 0..rounds {
                    // a worker that dies while it holds the turn: on the
                    // last round of every other machine
                    let dies = i % 2 == 0 && round == rounds - 1;
                    let body = AssertUnwindSafe(|| {
                        let _turn = TurnGuard {
                            shared: &shared,
                            idx: i,
                        };
                        if !shared.turns().request(i) {
                            match rx.recv_timeout(Duration::from_secs(30)) {
                                Ok(Msg::Turn) => {}
                                _ => panic!("{i}: no turn came"),
                            }
                        }
                        assert_eq!(shared.turns().holder(), Some(i), "told without the turn");
                        assert_eq!(active.fetch_add(1, Ordering::SeqCst), 0, "two at once");
                        granted.fetch_add(1, Ordering::SeqCst);
                        std::thread::yield_now();
                        active.fetch_sub(1, Ordering::SeqCst);
                        if dies {
                            std::panic::resume_unwind(Box::new("the worker died"));
                        }
                    });
                    let r = panic::catch_unwind(body);
                    assert_eq!(r.is_err(), dies, "{i} round {round}");
                }
                // no message is left over: every turn told was used
                assert!(rx.try_recv().is_err(), "{i}: a turn message too many");
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    assert_eq!(granted.load(Ordering::SeqCst), n * rounds);
    assert_eq!(*shared.turns(), Turns::default());
}

/// A worker that panics (here: in the consumer's callback) is reported as
/// died with the panic's text, whatever its payload, and the connect turn
/// it held goes on to the next machine. Nothing runs ssh: there is no
/// runtime dir and no ssh binary, so every connect fails at once.
#[test]
fn a_worker_that_dies_is_reported_and_passes_its_turn_on() {
    let ssh = Ssh::new(
        &ssh_config("/nonexistent/ssh"),
        std::path::Path::new("/nonexistent-as-h/rt"),
    );
    let auto = |name: &str| HostSpec {
        connect: ConnectMode::Auto,
        ..spec(name)
    };
    let (tx, rx) = mpsc::channel::<HostEvent>();
    let tx = Mutex::new(tx);
    let hosts = Hosts::start_with(
        ssh,
        vec![auto("a"), auto("b"), auto("c"), auto("d")],
        KEEPALIVE,
        move |e| {
            // each of a, b and c dies when its connect starts (it holds the
            // turn then), each with another kind of payload
            if e.kind == HostEventKind::State(HostState::Connecting) {
                match e.host.as_str() {
                    "a" => panic!("a died: {}", 1),
                    "b" => std::panic::panic_any("b died"),
                    "c" => std::panic::panic_any(42_u8),
                    _ => {}
                }
            }
            let _ = tx.lock().unwrap().send(e);
        },
    )
    .unwrap();
    let mut died = std::collections::BTreeMap::new();
    let mut d_failed = false;
    let deadline = Instant::now() + Duration::from_secs(20);
    while died.len() < 3 || !d_failed {
        let e = rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|_| panic!("died: {died:?}, d failed: {d_failed}"));
        match e.kind {
            HostEventKind::WorkerDied(why) => {
                died.insert(e.host, why);
            }
            HostEventKind::State(HostState::Failed(f)) if e.host == "d" => {
                // (the runtime dir does not exist either)
                assert!(!f.connection_open, "{f:?}");
                d_failed = true;
            }
            _ => {}
        }
    }
    assert_eq!(died["a"], "a died: 1");
    assert_eq!(died["b"], "b died");
    assert_eq!(died["c"], "panic");
    // nobody holds or waits for the turn any more
    common_wait(|| *hosts.shared.turns() == Turns::default());
    // a dead worker's machine takes no command; the others still do
    assert!(!hosts.send("a", HostCmd::Refresh));
    assert!(hosts.send("d", HostCmd::Refresh));
    hosts.stop();
}

/// Wait (at most 10 s) until `f` holds.
fn common_wait(f: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !f() {
        assert!(Instant::now() < deadline, "timed out");
        std::thread::sleep(Duration::from_millis(5));
    }
}
