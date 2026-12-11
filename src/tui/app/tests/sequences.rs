//! Generated sequences of what can happen to another machine while the user
//! works ("connected, answered, lost, answered late, removed", keys,
//! outcomes and saves in any order): after every step the state stays
//! consistent. A small hand-written generator with fixed seeds, so that a
//! failure names its seed and repeats.

use std::collections::{BTreeMap, BTreeSet};

use super::*;
use crate::core::api::{GroupCount, GroupSelection, Snapshot};
use crate::core::hosts::{Failure, Fetched, HostEvent, HostEventKind, HostState, Problem};

/// xorshift64*: enough to vary sequences, no dependency.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % (n as u64)).unwrap()
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
}

fn nugget() -> HostId {
    HostId::remote("nugget")
}

fn selections() -> Vec<GroupSelection> {
    vec![
        GroupSelection::Nothing,
        GroupSelection::All,
        GroupSelection::Groups(vec![]),
        GroupSelection::Groups(vec!["work".into()]),
        GroupSelection::Groups(vec!["play".into(), "".into()]),
        GroupSelection::Groups(vec!["gone".into()]),
    ]
}

/// The sessions there: a random part of a fixed pool, random statuses.
fn sessions_there(rng: &mut Rng) -> Vec<Session> {
    let groups = [Some("work"), Some("play"), None];
    let statuses = [
        Status::Running,
        Status::Stopped,
        Status::Idle,
        Status::Waiting,
        Status::Error,
    ];
    let mut out = Vec::new();
    for i in 0..6 {
        if rng.below(3) > 0 {
            let (g, st) = (*rng.pick(&groups), *rng.pick(&statuses));
            out.push(sess(&format!("n{i}"), &format!("there{i}"), g, st));
        }
    }
    out
}

fn snap_of(sessions: &[Session]) -> Snapshot {
    let mut names: BTreeMap<String, usize> = BTreeMap::new();
    for s in sessions {
        *names
            .entry(s.group.clone().unwrap_or_default())
            .or_default() += 1;
    }
    let groups = names
        .keys()
        .filter(|n| !n.is_empty())
        .map(|n| group(n))
        .collect();
    Snapshot {
        version: "9.9.9".into(),
        all_groups: names
            .into_iter()
            .map(|(name, sessions)| GroupCount {
                name,
                sessions,
                archived: 0,
            })
            .collect(),
        groups,
        sessions: sessions.to_vec(),
        panes: Some(snapshot(sessions, (WALL0 - 60_000) / 1000)),
        ..Snapshot::default()
    }
}

/// What was asked of the workers and not answered yet.
#[derive(Default)]
struct Open {
    runs: BTreeSet<u64>,
    saves: BTreeMap<u64, (String, GroupSelection)>,
}

impl Open {
    fn take(&mut self, h: &H, fx: &[Effect], log: &str) {
        for e in fx {
            // nothing is ever asked of a machine that is gone
            let host = match e {
                Effect::Run(r) => {
                    self.runs.insert(r.req);
                    Some(r.host.clone())
                }
                Effect::Host(HostEffect::SaveGroups { req, host, groups }) => {
                    self.saves.insert(*req, (host.clone(), groups.clone()));
                    Some(HostId::remote(host.clone()))
                }
                Effect::Host(HostEffect::Send { host, .. }) => Some(HostId::remote(host.clone())),
                Effect::Capture(c) => Some(c.host.clone()),
                Effect::Attach(k) => Some(k.host.clone()),
                _ => None,
            };
            if let Some(host) = host {
                assert!(h.app.world(&host).is_some(), "{e:?} for {host}\n{log}");
            }
        }
    }
}

/// The state is consistent: the selection and the scroll within the rows,
/// no row of a machine that is gone, every busy marker and every busy
/// dialog waiting for something still asked.
fn check(h: &H, open: &Open, log: &str) {
    let app = &h.app;
    let len = app.rows.len();
    if len == 0 {
        assert_eq!((app.selected, app.scroll), (0, 0), "{log}");
    } else {
        let height = app.list_height().max(1);
        assert!(app.selected < len, "{} of {len}\n{log}", app.selected);
        assert!(app.scroll <= app.selected, "{}\n{log}", app.scroll);
        // (counting the blank lines between machines)
        let top = |last| crate::tui::rows::top_for(&app.rows, last, height);
        assert!(top(app.selected) <= app.scroll, "{log}");
        assert!(app.scroll <= top(len - 1), "{log}");
    }
    for r in &app.rows {
        assert!(app.world(r.host()).is_some(), "{r:?}\n{log}");
    }
    // machine rows only while another machine is known (and, without a
    // filter, always then)
    let host_rows = app.rows.iter().any(|r| matches!(r, Row::Host { .. }));
    if !app.hosts_shown() {
        assert!(!host_rows, "{:?}\n{log}", h.titles());
    } else if app.filter.is_empty() && app.status_filter.is_none() {
        assert!(host_rows, "{:?}\n{log}", h.titles());
    }
    for w in app.worlds() {
        for id in w.pending.keys() {
            let key = SessionKey::new(w.host.clone(), id.clone());
            assert!(
                app.actions
                    .values()
                    .any(|a| a.session.as_ref() == Some(&key)),
                "{key} marked busy with nothing in flight\n{log}"
            );
        }
    }
    for req in app.actions.keys() {
        assert!(
            open.runs.contains(req),
            "{req} in flight, never asked\n{log}"
        );
    }
    if let Mode::Dialog(d) = &app.mode {
        if let Some(req) = d.busy() {
            let waits = match d {
                Dialog::Groups(_) => open.saves.contains_key(&req),
                _ => open.runs.contains(&req),
            };
            assert!(waits, "{d:?} waits for nothing\n{log}");
        }
    }
    for (host, (req, _)) in &app.groups_wanted {
        assert!(
            open.saves.contains_key(req),
            "{host} wants a save never asked\n{log}"
        );
    }
}

/// One generated step; what it was, for the log.
fn step(h: &mut H, rng: &mut Rng, open: &mut Open, log: &str) -> String {
    let known = h.app.world(&nugget()).is_some();
    let ev = |h: &mut H, kind: HostEventKind| {
        h.app.update(
            Msg::host_event(HostEvent {
                host: "nugget".into(),
                kind,
            }),
            h.now,
        )
    };
    let fetched = |h: &H, rng: &mut Rng, groups: GroupSelection| {
        HostEventKind::Snapshot(Box::new(Fetched {
            snapshot: snap_of(&sessions_there(rng)),
            groups,
            call: Duration::from_millis(5),
            rtt: Duration::from_millis(5),
            clock: None,
            received_ms: h.now.wall_ms,
        }))
    };
    let (what, fx) = match rng.below(14) {
        0 => (
            "connected".into(),
            ev(h, HostEventKind::State(HostState::Connected)),
        ),
        1 if known => {
            let g = h
                .app
                .world(&nugget())
                .unwrap()
                .link
                .as_ref()
                .unwrap()
                .groups
                .clone();
            let f = fetched(h, rng, g);
            ("answered".into(), ev(h, f))
        }
        2 => ("lost".into(), ev(h, HostEventKind::State(HostState::Lost))),
        3 => {
            let g = rng.pick(&selections()).clone();
            let f = fetched(h, rng, g.clone());
            (format!("answered late for {g:?}"), ev(h, f))
        }
        4 => {
            let s = if rng.below(2) == 0 {
                HostState::Connecting
            } else {
                HostState::Failed(Failure {
                    problem: Problem::Unreachable,
                    detail: "no route".into(),
                    connection_open: rng.below(2) == 0,
                })
            };
            (format!("{s:?}"), ev(h, HostEventKind::State(s)))
        }
        5 if known => {
            h.app.remove_host(&nugget());
            ("removed".into(), Vec::new())
        }
        5 => {
            let g = rng.pick(&selections()).clone();
            h.app.add_remote("nugget", "nugget", g.clone(), None);
            (format!("added with {g:?}"), Vec::new())
        }
        6 if !open.runs.is_empty() || rng.below(4) == 0 => {
            let reqs: Vec<u64> = open.runs.iter().copied().collect();
            let req = if reqs.is_empty() {
                9_999
            } else {
                *rng.pick(&reqs)
            };
            // (answered twice now and then)
            if rng.below(4) > 0 {
                open.runs.remove(&req);
            }
            let ids = ["a", "b", "c", "n0", "n1", "n2"];
            let result = match rng.below(3) {
                0 => Err(ActionFailed {
                    message: "failed".into(),
                    maybe_done: rng.below(2) == 0,
                }),
                1 => Ok(ActionOk {
                    select: Some((*rng.pick(&ids)).into()),
                    attach: Some((*rng.pick(&ids)).into()),
                    ..ActionOk::default()
                }),
                _ => Ok(ActionOk::default()),
            };
            (format!("done {req} {result:?}"), h.done(req, result))
        }
        7 if !open.saves.is_empty() => {
            let reqs: Vec<u64> = open.saves.keys().copied().collect();
            let req = *rng.pick(&reqs);
            let (host, groups) = open.saves[&req].clone();
            if rng.below(4) > 0 {
                open.saves.remove(&req);
            }
            let result = if rng.below(3) == 0 {
                Err("read-only".to_string())
            } else {
                Ok("config.toml".to_string())
            };
            let fx = h.app.update(
                Msg::HostGroupsSaved {
                    req,
                    host,
                    groups,
                    result: result.clone(),
                },
                h.now,
            );
            (format!("saved {req} {result:?}"), fx)
        }
        8 => {
            let s: Vec<Session> = three().into_iter().filter(|_| rng.below(3) > 0).collect();
            (
                format!("this machine: {} sessions", s.len()),
                h.status(s, vec![]),
            )
        }
        9 => ("tick".into(), h.advance(700)),
        _ => {
            let keys = [
                KeyCode::Char('j'),
                KeyCode::Char('k'),
                KeyCode::Char('g'),
                KeyCode::Char('G'),
                KeyCode::Char('h'),
                KeyCode::Char('l'),
                KeyCode::Char(' '),
                KeyCode::Enter,
                KeyCode::Esc,
                KeyCode::Char('y'),
                KeyCode::Char('n'),
                KeyCode::Char('x'),
                KeyCode::Char('s'),
                KeyCode::Char('d'),
                KeyCode::Char('p'),
                KeyCode::Char('C'),
                KeyCode::Char('v'),
                KeyCode::Char('R'),
                KeyCode::Char('m'),
                KeyCode::Char('f'),
                KeyCode::Char('A'),
                KeyCode::Char('/'),
                KeyCode::Tab,
                KeyCode::Down,
                KeyCode::End,
            ];
            let k = *rng.pick(&keys);
            (format!("key {k:?}"), h.code(k))
        }
    };
    let log = format!("{log}\n{what}");
    open.take(h, &fx, &log);
    check(h, open, &log);
    log
}

#[test]
fn any_order_of_connect_answer_loss_late_answer_and_removal_leaves_a_consistent_state() {
    for seed in 1..=300u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let mut h = H::sized(three(), vec![], (100, 14));
        let g = rng.pick(&selections()).clone();
        assert!(h.app.add_remote("nugget", "nugget", g.clone(), None));
        let mut open = Open::default();
        let mut log = format!("seed {seed}: nugget with {g:?}");
        check(&h, &open, &log);
        for _ in 0..80 {
            log = step(&mut h, &mut rng, &mut open, &log);
        }
        // everything asked answers: nothing stays in flight or busy
        h.app.mode = Mode::Normal;
        for _ in 0..10 {
            let runs: Vec<u64> = std::mem::take(&mut open.runs).into_iter().collect();
            let saves: Vec<(u64, (String, GroupSelection))> =
                std::mem::take(&mut open.saves).into_iter().collect();
            if runs.is_empty() && saves.is_empty() {
                break;
            }
            for req in runs {
                let fx = h.done(req, Ok(ActionOk::default()));
                open.take(&h, &fx, &log);
            }
            for (req, (host, groups)) in saves {
                let fx = h.app.update(
                    Msg::HostGroupsSaved {
                        req,
                        host,
                        groups,
                        result: Ok("config.toml".into()),
                    },
                    h.now,
                );
                open.take(&h, &fx, &log);
            }
        }
        assert!(open.runs.is_empty() && open.saves.is_empty(), "{log}");
        assert!(h.app.actions.is_empty(), "{log}");
        assert!(h.app.groups_wanted.is_empty(), "{log}");
        assert!(h.app.follow_saves.is_empty(), "{log}");
        assert!(h.app.worlds().all(|w| w.pending.is_empty()), "{log}");
        check(&h, &open, &log);
    }
}
