//! Actions on another machine's rows (`docs/multi-machine.md` section 8.2):
//! offered and sent exactly while its rows are live, with that machine's
//! sessions and groups in every dialog; the new-session dialog's machine
//! field; the groups shown following an action; recover across machines.

use std::collections::HashSet;

use super::*;
use crate::core::api::{ConfigInfo, GroupCount, GroupSelection, Snapshot};
use crate::core::hosts::{Failure, Fetched, HostCmd, HostEvent, HostEventKind, HostState, Problem};
use crate::core::recover::RecoverSummary;

fn nugget() -> HostId {
    HostId::remote("nugget")
}

/// Every state a machine can be in.
fn states() -> Vec<HostState> {
    let failed = |problem, open| {
        HostState::Failed(Failure {
            problem,
            detail: "in detail".into(),
            connection_open: open,
        })
    };
    vec![
        HostState::NotConnected,
        HostState::Waiting,
        HostState::Connecting,
        HostState::Connected,
        failed(Problem::Unreachable, false),
        failed(Problem::LoginFailed, false),
        failed(Problem::NeedsUpdate, true),
        HostState::Lost,
    ]
}

fn nug_config() -> ConfigInfo {
    ConfigInfo {
        default_tool: "shell".into(),
        default_account: Some("lab".into()),
        tools: vec!["claude".into(), "shell".into(), "codex".into()],
        accounts: vec!["lab".into(), "home".into()],
    }
}

fn snap(sessions: &[Session], groups: &[Group], recover: usize) -> Snapshot {
    Snapshot {
        version: "9.9.9".into(),
        config: nug_config(),
        all_groups: groups
            .iter()
            .map(|g| GroupCount {
                name: g.name.clone(),
                sessions: 1,
                archived: 0,
            })
            .collect(),
        groups: groups.to_vec(),
        sessions: sessions.to_vec(),
        panes: Some(snapshot(sessions, (WALL0 - 60_000) / 1000)),
        recover: RecoverSummary {
            count: recover,
            after_server_exit: false,
        },
        ..Snapshot::default()
    }
}

/// A Claude session there that can be forked.
fn forkable(id: &str, title: &str, group: Option<&str>, status: Status) -> Session {
    let mut s = sess(id, title, group, status);
    s.tool_session_id = Some("0a1b2c3d-1111-4222-8333-444455556666".into());
    s.tool_resumable = true;
    s
}

/// This machine's sessions and nugget's: the same ids and group names on
/// both.
fn both() -> (Vec<Session>, Vec<Session>) {
    (
        vec![
            sess("a", "alpha", Some("work"), Status::Running),
            sess("b", "beta", Some("work"), Status::Stopped),
        ],
        vec![
            forkable("a", "getaway", Some("work"), Status::Running),
            sess("b", "cold", Some("work"), Status::Stopped),
        ],
    )
}

impl H {
    fn nug(&mut self, groups: GroupSelection) {
        assert!(self.app.add_remote("nugget", "nugget", groups, None));
    }

    fn nug_ev(&mut self, kind: HostEventKind) -> Vec<Effect> {
        self.app.update(
            Msg::host_event(HostEvent {
                host: "nugget".into(),
                kind,
            }),
            self.now,
        )
    }

    fn nug_state(&mut self, s: HostState) -> Vec<Effect> {
        self.nug_ev(HostEventKind::State(s))
    }

    fn nug_fetched(&mut self, s: &[Session], g: &[Group], recover: usize) -> Vec<Effect> {
        let groups = self.nug_link().groups.clone();
        self.nug_ev(HostEventKind::Snapshot(Box::new(Fetched {
            snapshot: snap(s, g, recover),
            groups,
            call: Duration::from_millis(40),
            rtt: Duration::from_millis(12),
            clock: None,
            received_ms: self.now.wall_ms,
        })))
    }

    /// Nugget connected (and answered) with `s` in `work`, its groups
    /// shown being `groups`.
    fn nug_connected(&mut self, groups: GroupSelection, s: &[Session]) {
        self.nug(groups);
        self.nug_state(HostState::Connected);
        self.nug_fetched(s, &[group("work")], 0);
        if matches!(self.app.mode, Mode::Dialog(Dialog::Groups(_))) {
            self.code(KeyCode::Esc);
        }
    }

    fn nug_link(&self) -> &Link {
        self.app.world(&nugget()).unwrap().link.as_ref().unwrap()
    }

    fn select_nug(&mut self, title: &str) {
        let i = self
            .app
            .rows
            .iter()
            .position(|r| {
                matches!(r, Row::Session { host, .. } if *host == nugget())
                    && self.app.row_session(r).unwrap().title == title
            })
            .unwrap_or_else(|| panic!("no {title} of nugget: {:?}", self.titles()));
        self.app.selected = i;
        self.app.update(Msg::Tick, self.now);
    }

    fn select_nug_group(&mut self) {
        self.select_row(|r| matches!(r, Row::Group { host, .. } if *host == nugget()));
    }

    fn select_nug_host(&mut self) {
        self.select_row(|r| matches!(r, Row::Host { host, .. } if *host == nugget()));
    }

    fn flash_now(&self) -> String {
        self.app
            .flash
            .as_ref()
            .map(|f| f.text.clone())
            .unwrap_or_default()
    }

    fn new_form(&self) -> &NewForm {
        match &self.app.mode {
            Mode::Dialog(Dialog::New(f)) => f,
            m => panic!("no new dialog: {m:?}"),
        }
    }
}

fn sends(fx: &[Effect]) -> Vec<(&str, &HostCmd)> {
    fx.iter()
        .filter_map(|e| match e {
            Effect::Host(HostEffect::Send { host, cmd }) => Some((host.as_str(), cmd)),
            _ => None,
        })
        .collect()
}

fn saves(fx: &[Effect]) -> Vec<(u64, &str, &GroupSelection)> {
    fx.iter()
        .filter_map(|e| match e {
            Effect::Host(HostEffect::SaveGroups { req, host, groups }) => {
                Some((*req, host.as_str(), groups))
            }
            _ => None,
        })
        .collect()
}

fn work_shown() -> GroupSelection {
    GroupSelection::Groups(vec!["work".into()])
}

/// The keys of every action on a row (and the dialogs they open, filled
/// and confirmed): what the reducer sends for them.
fn press_everything(h: &mut H) -> Vec<Effect> {
    let mut fx = Vec::new();
    for k in ['s', 'x', 'r', 'a', 'f'] {
        fx.extend(h.key(k));
    }
    for (open, confirm) in [
        ('d', KeyCode::Char('y')),
        ('R', KeyCode::Enter),
        ('m', KeyCode::Enter),
        ('n', KeyCode::Enter),
        ('c', KeyCode::Enter),
        ('F', KeyCode::Enter),
    ] {
        fx.extend(h.key(open));
        if open == 'R' || open == 'm' {
            fx.extend(h.typ("x"));
        }
        fx.extend(h.code(confirm));
        h.app.mode = Mode::Normal;
    }
    fx.extend(h.code(KeyCode::Enter));
    if matches!(h.app.mode, Mode::Dialog(_)) {
        fx.extend(h.key('y'));
    }
    h.app.mode = Mode::Normal;
    fx
}

// ----- offered and sent exactly while live ------------------------------------------

#[test]
fn every_action_works_on_a_live_machine_and_none_otherwise() {
    for state in states() {
        let (here, there) = both();
        let mut h = H::new(here, vec![group("work")]);
        h.nug_connected(work_shown(), &there);
        h.nug_state(state.clone());
        let live = h.app.world(&nugget()).unwrap().live();
        assert_eq!(live, state == HostState::Connected, "{state:?}");
        for row in ["session", "group", "machine"] {
            match row {
                "session" => h.select_nug("getaway"),
                "group" => h.select_nug_group(),
                _ => h.select_nug_host(),
            }
            let cmds: &[Cmd] = match row {
                "session" => &[
                    Cmd::Stop,
                    Cmd::Restart,
                    Cmd::Delete,
                    Cmd::Rename,
                    Cmd::Move,
                    Cmd::Fork,
                    Cmd::ForkOptions,
                    Cmd::New,
                    Cmd::NewChild,
                    Cmd::Attach,
                ],
                "group" => &[Cmd::Delete, Cmd::Rename, Cmd::New],
                _ => &[Cmd::New],
            };
            for c in cmds {
                assert_eq!(h.app.offers(*c), live, "{state:?} {row} {c:?}");
            }
            // what is offered whatever the state
            assert!(h.app.offers(Cmd::Connect), "{state:?} {row}");
            assert!(h.app.offers(Cmd::Filter), "{state:?} {row}");
            let fx = press_everything(&mut h);
            let reqs = requests(&fx);
            if live {
                // (a machine row: only a new session, which needs a path)
                assert!(row == "machine" || !reqs.is_empty(), "{state:?} {row}");
                assert!(reqs.iter().all(|r| r.host == nugget()), "{state:?} {row}");
                assert!(
                    reqs.iter().all(|r| r.shown == work_shown()),
                    "{state:?} {row}"
                );
            } else {
                assert!(reqs.is_empty(), "{state:?} {row}: {reqs:?}");
                // and says why
                let t = h.flash_now();
                assert!(t.contains("nugget"), "{state:?} {row}: {t}");
            }
            // no login (Enter on a machine row connects it: the user's key)
            assert!(
                row == "machine" || !sends(&fx).iter().any(|(_, c)| **c == HostCmd::Connect),
                "{state:?} {row}"
            );
            h.app.flash = None;
        }
    }
}

#[test]
fn each_key_sends_its_action_for_that_machines_session() {
    let (here, there) = both();
    let mut h = H::new(here, vec![group("work")]);
    h.nug_connected(work_shown(), &there);
    h.select_nug("getaway");
    let one = |h: &mut H, k: char| -> ActionRequest {
        let fx = h.key(k);
        let r = requests(&fx);
        assert_eq!(r.len(), 1, "{k}: {fx:?}");
        let r = r[0].clone();
        h.done(r.req, Ok(ActionOk::default()));
        r
    };
    assert_eq!(one(&mut h, 'x').action, Action::Stop("a".into()));
    assert_eq!(one(&mut h, 'r').action, Action::Restart("a".into()));
    // a quick fork: the defaults, started
    let r = one(&mut h, 'f');
    assert_eq!(
        r.action,
        Action::Fork(ForkRequest {
            source: "a".into(),
            title: None,
            group: None,
            start: true
        })
    );
    assert_eq!((r.host, r.shown), (nugget(), work_shown()));
    // stopped: s starts it there
    h.select_nug("cold");
    assert_eq!(one(&mut h, 's').action, Action::Start("b".into()));
    // a finished turn there: a acknowledges it there, only while live
    let mut there = both().1;
    there[0].status = Status::Waiting;
    there[0].status_detail = Some(crate::core::hook::DETAIL_TURN_COMPLETE.into());
    h.nug_fetched(&there, &[group("work")], 0);
    h.select_nug("getaway");
    assert!(h.app.offers(Cmd::Ack));
    assert_eq!(one(&mut h, 'a').action, Action::Ack("a".into()));
    h.nug_state(HostState::Lost);
    assert!(!h.app.offers(Cmd::Ack));
    assert!(requests(&h.key('a')).is_empty());
    h.nug_state(HostState::Connected);
    // this machine's same ids are left alone
    assert!(h.app.local.pending.is_empty());
}

#[test]
fn enter_on_a_stopped_session_there_starts_it_there_then_attaches_there() {
    let (here, there) = both();
    let mut h = H::new(here, vec![group("work")]);
    h.nug_connected(work_shown(), &there);
    h.select_nug("cold");
    assert_eq!(
        h.app
            .enter_action(&nugget(), h.app.selected_session().unwrap()),
        EnterAction::StartAttach
    );
    h.code(KeyCode::Enter);
    let fx = h.key('y');
    let r = requests(&fx);
    assert_eq!(
        (&r[0].host, &r[0].action),
        (&nugget(), &Action::StartThenAttach("b".into()))
    );
    // busy there, not here
    assert!(h.app.pending_of(&nugget(), "b").is_some());
    assert!(h.app.pending_of(&HostId::Local, "b").is_none());
    let fx = h.done(
        r[0].req,
        Ok(ActionOk {
            attach: Some("b".into()),
            ..ActionOk::default()
        }),
    );
    assert!(fx.contains(&Effect::Attach(SessionKey::new(nugget(), "b"))));
    // its watcher answers afresh; this machine's status pass is not asked
    assert!(sends(&fx).contains(&("nugget", &HostCmd::Refresh)));
    assert!(!fx.contains(&Effect::RefreshStatus));
    // the connection went before the confirmation: nothing is sent
    h.code(KeyCode::Enter);
    h.nug_state(HostState::Lost);
    let fx = h.key('y');
    assert!(requests(&fx).is_empty(), "{fx:?}");
    assert!(h.flash_now().contains("connection to nugget was lost"));
}

#[test]
fn an_error_there_is_shown_and_the_machine_is_asked_afresh() {
    let (here, there) = both();
    let mut h = H::new(here, vec![group("work")]);
    h.nug_connected(work_shown(), &there);
    h.select_nug("getaway");
    let fx = h.key('x');
    let fx = h.done(req_of(&fx), Err("nugget: no session 'a'".into()));
    assert!(sends(&fx).contains(&("nugget", &HostCmd::Refresh)));
    assert!(
        h.flash_now()
            .contains("stop getaway failed: nugget: no session 'a'")
    );
    // a rename refused there (its title clash): in the dialog, which stays
    h.key('R');
    h.typ("2");
    let fx = h.code(KeyCode::Enter);
    let fx = h.done(
        req_of(&fx),
        Err("nugget: a session titled 'getaway2' already exists in group 'work'".into()),
    );
    assert!(sends(&fx).contains(&("nugget", &HostCmd::Refresh)));
    match &h.app.mode {
        Mode::Dialog(Dialog::Rename(p)) => {
            assert!(p.error.as_deref().unwrap().contains("already exists"));
            assert_eq!(p.host, nugget());
        }
        m => panic!("{m:?}"),
    }
}

#[test]
fn a_dialog_whose_machine_went_away_says_so_and_sends_nothing() {
    let (here, there) = both();
    let mut h = H::new(here, vec![group("work")]);
    h.nug_connected(work_shown(), &there);
    h.select_nug("getaway");
    for open in ['R', 'm', 'F', 'n'] {
        h.key(open);
        h.nug_state(HostState::Lost);
        let fx = h.code(KeyCode::Enter);
        assert!(requests(&fx).is_empty(), "{open}: {fx:?}");
        let error = match &h.app.mode {
            Mode::Dialog(Dialog::Rename(p) | Dialog::Move(p)) => p.error.clone(),
            Mode::Dialog(Dialog::Fork(f)) => f.error.clone(),
            Mode::Dialog(Dialog::New(f)) => f.error.clone(),
            m => panic!("{open}: {m:?}"),
        };
        assert!(
            error.as_deref().unwrap_or("").contains("nugget was lost"),
            "{open}: {error:?}"
        );
        h.code(KeyCode::Esc);
        // live again only with a fresh answer after the reconnect
        h.nug_state(HostState::Connected);
        h.nug_fetched(&there, &[group("work")], 0);
    }
}

#[test]
fn equal_ids_and_group_names_on_two_machines_stay_apart() {
    let (here, there) = both();
    let mut h = H::new(here, vec![group("work")]);
    h.nug_connected(work_shown(), &there);
    // busy there: the same id here is not
    h.select_nug("getaway");
    h.key('x');
    assert!(h.app.pending_of(&nugget(), "a").is_some());
    h.select_title("alpha");
    let fx = h.key('x');
    let r = requests(&fx);
    assert_eq!(
        (&r[0].host, &r[0].action),
        (&HostId::Local, &Action::Stop("a".into()))
    );
    // its group delete: confirmed and sent for that machine
    h.select_nug_group();
    h.key('d');
    let Mode::Dialog(Dialog::Confirm(c)) = &h.app.mode else {
        panic!("confirm expected")
    };
    assert_eq!(c.kind, ConfirmKind::DeleteGroup(nugget(), "work".into()));
    let fx = h.key('y');
    let r = requests(&fx);
    assert_eq!(
        (&r[0].host, &r[0].action),
        (&nugget(), &Action::DeleteGroup("work".into()))
    );
    h.done(r[0].req, Ok(ActionOk::default()));
    // this machine's group of that name is still there
    assert_eq!(h.app.local.groups[0].name, "work");
}

/// Separate machines with the same names in them: this machine and two
/// others, `lab` and `cluster`, each with a group `home` that holds a
/// running `shell` (the same id on each). Three groups and three sessions,
/// each under its own machine's row; a fold applies to that machine's
/// group alone, an action to that machine's session alone; a machine
/// given another name here keeps its folds.
#[test]
fn the_same_group_and_session_on_three_machines_stay_apart() {
    let shell = || vec![sess("a", "shell", Some("home"), Status::Running)];
    let connect = |h: &mut H, name: &str, view: Option<&str>| {
        assert!(h.app.add_remote(name, name, GroupSelection::All, view));
        for kind in [
            HostEventKind::State(HostState::Connected),
            HostEventKind::Snapshot(Box::new(Fetched {
                snapshot: snap(&shell(), &[group("home")], 0),
                groups: GroupSelection::All,
                call: Duration::from_millis(40),
                rtt: Duration::from_millis(12),
                clock: None,
                received_ms: h.now.wall_ms,
            })),
        ] {
            let host = name.to_string();
            h.app
                .update(Msg::host_event(HostEvent { host, kind }), h.now);
        }
    };
    let (lab, cluster) = (HostId::remote("lab"), HostId::remote("cluster"));
    let mut h = H::new(shell(), vec![group("home")]);
    connect(&mut h, "lab", None);
    connect(&mut h, "cluster", None);
    let all = [
        "@local", "#home", "shell", "@cluster", "#home", "shell", "@lab", "#home", "shell",
    ];
    assert_eq!(h.titles(), all);
    for host in [&HostId::Local, &lab, &cluster] {
        let w = h.app.world(host).unwrap();
        assert_eq!(w.groups.len(), 1, "{host}");
        assert_eq!(w.sessions.len(), 1, "{host}");
    }

    // lab's `home` folded: only lab's, stored as lab's view
    h.select_row(|r| matches!(r, Row::Group { host, .. } if *host == lab));
    let fx = h.key('h');
    assert_eq!(
        h.titles(),
        [
            "@local", "#home", "shell", "@cluster", "#home", "shell", "@lab", "+home"
        ]
    );
    let v = views(&fx);
    assert_eq!(v.len(), 1, "{fx:?}");
    assert_eq!(v[0].0, "tui.host.lab");
    assert_eq!(
        parse_view(v[0].1).1,
        HashSet::from([Some("home".to_string())])
    );
    let lab_view = v[0].1.to_string();

    // cluster's `shell` stopped: sent to cluster alone
    h.select_row(|r| matches!(r, Row::Session { host, .. } if *host == cluster));
    let fx = h.key('x');
    let r = requests(&fx);
    assert_eq!(r.len(), 1, "{fx:?}");
    assert_eq!(
        (&r[0].host, &r[0].action),
        (&cluster, &Action::Stop("a".into()))
    );
    assert!(h.app.pending_of(&cluster, "a").is_some());
    assert!(h.app.pending_of(&lab, "a").is_none());
    assert!(h.app.pending_of(&HostId::Local, "a").is_none());

    // after `host rename lab office` (which moves the stored view) and a
    // restart: the same machine under its new name, its fold kept
    let mut h = H::new(shell(), vec![group("home")]);
    connect(&mut h, "office", Some(&lab_view));
    connect(&mut h, "cluster", None);
    assert_eq!(
        h.titles(),
        [
            "@local", "#home", "shell", "@cluster", "#home", "shell", "@office", "+home"
        ]
    );
}

// ----- the new-session dialog's machine field ----------------------------------------

#[test]
fn without_other_machines_the_new_dialog_has_no_machine_field() {
    let mut h = H::new(three(), vec![]);
    h.key('n');
    let f = h.new_form();
    assert_eq!(f.machine, MachineField::None);
    assert_eq!(f.fields(), NewField::ALL.to_vec());
    assert_eq!(f.host, HostId::Local);
    assert_eq!(h.app.choices_for(&HostId::Local).tools, settings().tools);
}

#[test]
fn the_machine_field_defaults_to_the_rows_machine_and_offers_the_live_ones() {
    let (here, there) = both();
    let mut h = H::new(here, vec![group("work")]);
    h.nug_connected(work_shown(), &there);
    // a second machine, not connected: not offered
    assert!(h.app.add_remote("zeta", "zeta", GroupSelection::All, None));
    assert_eq!(h.app.new_session_machines(), vec![HostId::Local, nugget()]);
    h.select_nug("getaway");
    h.key('n');
    let f = h.new_form().clone();
    assert_eq!(f.machine, MachineField::Choice);
    assert_eq!(f.fields()[0], NewField::Machine);
    assert_eq!(f.host, nugget());
    // that machine's path as it is, its group, its tools and accounts
    assert_eq!(f.path.value(), "/work/getaway");
    assert_eq!(f.group.value(), "work");
    let c = h.app.choices_for(&nugget());
    assert_eq!(
        c,
        Choices {
            tools: nug_config().tools,
            default_tool: "shell".into(),
            accounts: nug_config().accounts,
            default_account: Some("lab".into()),
        }
    );
    assert_eq!(c.tools[f.tool], "shell");
    // back to the machine field: ← to this machine
    h.code(KeyCode::BackTab);
    assert_eq!(h.new_form().focus, NewField::Machine);
    h.code(KeyCode::Left);
    let f = h.new_form().clone();
    assert_eq!(f.host, HostId::Local);
    // the proposals follow (this machine's working directory, no group)
    assert_eq!(f.path.value(), "~/code");
    assert_eq!(f.group.value(), "");
    assert_eq!(settings().tools[f.tool], "shell");
    // a typed path stays
    h.code(KeyCode::Tab);
    h.code(KeyCode::Tab);
    h.typ("/x");
    h.code(KeyCode::BackTab);
    h.code(KeyCode::BackTab);
    h.code(KeyCode::Right);
    let f = h.new_form().clone();
    assert_eq!(f.host, nugget());
    assert_eq!(f.path.value(), "~/code/x");
    assert_eq!(f.group.value(), "work");
    // its tool choice: that machine's; the request carries it
    for _ in 0..4 {
        h.code(KeyCode::Tab);
    }
    assert_eq!(h.new_form().focus, NewField::Tool);
    h.code(KeyCode::Right);
    h.code(KeyCode::Tab);
    h.code(KeyCode::Right);
    let fx = h.code(KeyCode::Enter);
    let r = requests(&fx);
    assert_eq!(r[0].host, nugget());
    let Action::Add(a) = &r[0].action else {
        panic!("{r:?}")
    };
    assert_eq!(
        (a.tool.as_str(), a.account.as_deref(), a.path.as_str()),
        ("codex", Some("lab"), "~/code/x")
    );
    assert_eq!(a.group.as_deref(), Some("work"));
}

#[test]
fn a_child_is_made_on_its_parents_machine_only() {
    let (here, there) = both();
    let mut h = H::new(here, vec![group("work")]);
    h.nug_connected(work_shown(), &there);
    h.select_nug("getaway");
    h.key('c');
    assert_eq!(h.new_form().machine, MachineField::Fixed);
    h.code(KeyCode::BackTab);
    assert_eq!(h.new_form().focus, NewField::Machine);
    h.code(KeyCode::Right);
    h.code(KeyCode::Left);
    assert_eq!(h.new_form().host, nugget());
    let fx = h.code(KeyCode::Enter);
    let r = requests(&fx);
    let Action::Add(a) = &r[0].action else {
        panic!("{r:?}")
    };
    assert_eq!((&r[0].host, a.parent.as_deref()), (&nugget(), Some("a")));
}

#[test]
fn a_machine_without_a_known_config_offers_the_two_tools_everyone_has() {
    let mut h = H::new(three(), vec![]);
    h.nug(GroupSelection::All);
    let c = h.app.choices_for(&nugget());
    assert_eq!(c.tools, vec!["claude".to_string(), "shell".to_string()]);
    assert_eq!(c.default_tool, "claude");
    assert!(c.accounts.is_empty());
    // an answer without one (an older agent-swarm there): the same
    h.nug_state(HostState::Connected);
    let groups = h.nug_link().groups.clone();
    let mut s = snap(&[], &[], 0);
    s.config = ConfigInfo::default();
    h.nug_ev(HostEventKind::Snapshot(Box::new(Fetched {
        snapshot: s,
        groups,
        call: Duration::ZERO,
        rtt: Duration::ZERO,
        clock: None,
        received_ms: WALL0,
    })));
    let c = h.app.choices_for(&nugget());
    assert_eq!(c.tools, vec!["claude".to_string(), "shell".to_string()]);
    assert_eq!(c.default_tool_index(), 0);
}

// ----- the groups shown follow ------------------------------------------------------

#[test]
fn a_new_session_in_a_group_not_shown_adds_it_to_the_selection() {
    let (here, there) = both();
    let mut h = H::new(here, vec![group("work")]);
    h.nug_connected(work_shown(), &there);
    h.select_nug("getaway");
    h.key('n');
    // into a new group
    for _ in 0..2 {
        h.code(KeyCode::Tab);
    }
    assert_eq!(h.new_form().focus, NewField::Group);
    h.code(KeyCode::End);
    for _ in 0..4 {
        h.code(KeyCode::Backspace);
    }
    h.typ(" play ");
    let fx = h.code(KeyCode::Enter);
    let fx = h.done(
        req_of(&fx),
        Ok(ActionOk {
            message: Some("created x".into()),
            select: Some("new1".into()),
            ..ActionOk::default()
        }),
    );
    let want = GroupSelection::Groups(vec!["work".into(), "play".into()]);
    let s = saves(&fx);
    assert_eq!(s.len(), 1, "{fx:?}");
    assert_eq!((s[0].1, s[0].2), ("nugget", &want));
    assert!(sends(&fx).contains(&("nugget", &HostCmd::Refresh)));
    let t = h.flash_now();
    assert!(
        t.contains("created x") && t.contains("group 'play' of nugget"),
        "{t}"
    );
    // saved: the machine is told, and says nothing more
    let fx = h.app.update(
        Msg::HostGroupsSaved {
            req: s[0].0,
            host: "nugget".into(),
            groups: want.clone(),
            result: Ok("~/.config/agent-swarm/config.toml".into()),
        },
        h.now,
    );
    assert!(sends(&fx).contains(&("nugget", &HostCmd::SetGroups(want.clone()))));
    assert_eq!(h.nug_link().groups, want);
    assert!(h.flash_now().contains("created x"), "{}", h.flash_now());
    // the session is selected once it appears there
    let mut there = there.clone();
    there.push(sess("new1", "x", Some("play"), Status::Idle));
    h.nug_fetched(&there, &[group("work"), group("play")], 0);
    assert_eq!(
        h.app.selected_session_key(),
        Some(SessionKey::new(nugget(), "new1"))
    );
}

#[test]
fn moves_forks_renames_and_deletes_keep_the_selection_in_step() {
    let (here, there) = both();
    let mut h = H::new(here, vec![group("work")]);
    h.nug_connected(
        GroupSelection::Groups(vec!["work".into(), "old".into()]),
        &there,
    );
    let follow = |h: &mut H, action: Action| -> Option<GroupSelection> {
        let req = {
            let mut fx = Vec::new();
            let r = h.app.run(&nugget(), action, "x".into(), None, &mut fx);
            assert_eq!(requests(&fx).len(), 1);
            r
        };
        let fx = h.done(req, Ok(ActionOk::default()));
        let s = saves(&fx);
        let got = s.first().map(|(r, _, g)| (*r, (*g).clone()));
        if let Some((r, g)) = &got {
            h.app.update(
                Msg::HostGroupsSaved {
                    req: *r,
                    host: "nugget".into(),
                    groups: g.clone(),
                    result: Ok("cfg".into()),
                },
                h.now,
            );
        }
        got.map(|(_, g)| g)
    };
    let l = |v: &[&str]| GroupSelection::Groups(v.iter().map(|s| (*s).to_string()).collect());
    // a move into a shown group: nothing; into another: added
    let mv = |g: Option<&str>| Action::Move {
        id: "a".into(),
        group: g.map(str::to_string),
    };
    assert_eq!(follow(&mut h, mv(Some("work"))), None);
    assert_eq!(
        follow(&mut h, mv(Some("x"))),
        Some(l(&["work", "old", "x"]))
    );
    // ungrouped: "" is added
    assert_eq!(follow(&mut h, mv(None)), Some(l(&["work", "old", "x", ""])));
    // a fork into its source's group: nothing; into a new one: added
    let fork = |g: Option<Option<&str>>| {
        Action::Fork(ForkRequest {
            source: "a".into(),
            title: None,
            group: g.map(|g| g.map(str::to_string)),
            start: true,
        })
    };
    assert_eq!(follow(&mut h, fork(None)), None);
    assert_eq!(
        follow(&mut h, fork(Some(Some("y")))),
        Some(l(&["work", "old", "x", "", "y"]))
    );
    // a rename: the old name replaced (in its place)
    let rename = |from: Option<&str>, to: &str| Action::RenameGroup {
        from: from.map(str::to_string),
        to: to.into(),
    };
    assert_eq!(
        follow(&mut h, rename(Some("old"), "new")),
        Some(l(&["work", "new", "x", "", "y"]))
    );
    // to a name shown already: the old one goes
    assert_eq!(
        follow(&mut h, rename(Some("new"), "x")),
        Some(l(&["work", "x", "", "y"]))
    );
    // the ungrouped sessions into a group: "" becomes it
    assert_eq!(
        follow(&mut h, rename(None, "loose")),
        Some(l(&["work", "x", "loose", "y"]))
    );
    // a group not shown renamed: nothing
    assert_eq!(follow(&mut h, rename(Some("hidden"), "z")), None);
    // a delete: its name goes
    assert_eq!(
        follow(&mut h, Action::DeleteGroup("y".into())),
        Some(l(&["work", "x", "loose"]))
    );
    assert_eq!(follow(&mut h, Action::DeleteGroup("hidden".into())), None);
    // a group with sessions: they are ungrouped now, and stay shown
    assert_eq!(
        follow(&mut h, Action::DeleteGroup("work".into())),
        Some(l(&["x", "loose", ""]))
    );
    // a failed action changes nothing
    let mut fx = Vec::new();
    let req = h
        .app
        .run(&nugget(), mv(Some("q")), "x".into(), None, &mut fx);
    assert!(saves(&h.done(req, Err("no".into()))).is_empty());
    // this machine's actions never touch a selection
    let mut fx = Vec::new();
    let req = h
        .app
        .run(&HostId::Local, mv(Some("q")), "x".into(), None, &mut fx);
    assert!(saves(&h.done(req, Ok(ActionOk::default()))).is_empty());
}

#[test]
fn all_groups_needs_nothing_and_nothing_chosen_becomes_the_group() {
    let (here, there) = both();
    let mut h = H::new(here.clone(), vec![group("work")]);
    h.nug_connected(GroupSelection::All, &there);
    let mut fx = Vec::new();
    let mv = Action::Move {
        id: "a".into(),
        group: Some("x".into()),
    };
    let req = h.app.run(&nugget(), mv.clone(), "x".into(), None, &mut fx);
    assert!(saves(&h.done(req, Ok(ActionOk::default()))).is_empty());
    // nothing chosen yet (a new session from its machine row)
    let mut h = H::new(here, vec![group("work")]);
    h.nug_connected(GroupSelection::Nothing, &[]);
    let mut fx = Vec::new();
    let req = h.app.run(&nugget(), mv, "x".into(), None, &mut fx);
    let fx = h.done(req, Ok(ActionOk::default()));
    assert_eq!(saves(&fx)[0].2, &GroupSelection::Groups(vec!["x".into()]));
}

#[test]
fn two_actions_before_the_first_save_answered_keep_both_groups() {
    let (here, there) = both();
    let mut h = H::new(here, vec![group("work")]);
    h.nug_connected(work_shown(), &there);
    let mv = |g: &str| Action::Move {
        id: "a".into(),
        group: Some(g.into()),
    };
    let mut fx = Vec::new();
    let r1 = h.app.run(&nugget(), mv("x"), "x".into(), None, &mut fx);
    let r2 = h.app.run(&nugget(), mv("y"), "y".into(), None, &mut fx);
    let s1 = h.done(r1, Ok(ActionOk::default()));
    let s2 = h.done(r2, Ok(ActionOk::default()));
    let (q1, q2) = (saves(&s1)[0].0, saves(&s2)[0].0);
    assert_eq!(
        saves(&s2)[0].2,
        &GroupSelection::Groups(vec!["work".into(), "x".into(), "y".into()])
    );
    for (q, g) in [(q1, saves(&s1)[0].2.clone()), (q2, saves(&s2)[0].2.clone())] {
        h.app.update(
            Msg::HostGroupsSaved {
                req: q,
                host: "nugget".into(),
                groups: g,
                result: Ok("cfg".into()),
            },
            h.now,
        );
    }
    assert_eq!(
        h.nug_link().groups,
        GroupSelection::Groups(vec!["work".into(), "x".into(), "y".into()])
    );
    // the next one starts from what was saved
    let r3 = h.app.run(&nugget(), mv("z"), "z".into(), None, &mut fx);
    let s3 = h.done(r3, Ok(ActionOk::default()));
    assert_eq!(
        saves(&s3)[0].2,
        &GroupSelection::Groups(vec!["work".into(), "x".into(), "y".into(), "z".into()])
    );
}

#[test]
fn a_failed_save_is_said_and_the_action_still_counts() {
    let (here, there) = both();
    let mut h = H::new(here, vec![group("work")]);
    h.nug_connected(work_shown(), &there);
    let mut fx = Vec::new();
    let mv = Action::Move {
        id: "a".into(),
        group: Some("x".into()),
    };
    let req = h.app.run(&nugget(), mv, "move".into(), None, &mut fx);
    let fx = h.done(
        req,
        Ok(ActionOk {
            message: Some("moved getaway to x".into()),
            ..ActionOk::default()
        }),
    );
    assert!(h.flash_now().contains("moved getaway to x"));
    let q = saves(&fx)[0].0;
    let fx = h.app.update(
        Msg::HostGroupsSaved {
            req: q,
            host: "nugget".into(),
            groups: GroupSelection::All,
            result: Err("config.toml: read-only".into()),
        },
        h.now,
    );
    assert!(sends(&fx).is_empty());
    let t = h.flash_now();
    assert!(
        t.contains("groups of nugget not saved: config.toml: read-only"),
        "{t}"
    );
    assert!(t.contains("group 'x' is not shown here"), "{t}");
    assert_eq!(h.nug_link().groups, work_shown());
    assert_eq!(h.app.flash.as_ref().map(|f| f.level), Some(Level::Error));
}

// ----- recover --------------------------------------------------------------------

#[test]
fn recover_counts_and_runs_on_every_live_machine_within_its_groups() {
    let (here, there) = both();
    let mut h = H::new(here, vec![group("work")]);
    h.nug(work_shown());
    // not connected: its count (of the cache) is not counted
    h.app.local.recover = RecoverSummary {
        count: 3,
        after_server_exit: false,
    };
    assert_eq!(h.app.recover_total(), 3);
    assert_eq!(h.app.recover_where(), None);
    h.nug_state(HostState::Connected);
    h.nug_fetched(&there, &[group("work")], 2);
    if matches!(h.app.mode, Mode::Dialog(_)) {
        h.code(KeyCode::Esc);
    }
    assert_eq!(h.app.recover_total(), 5);
    assert_eq!(
        h.app.recover_where().as_deref(),
        Some("3 here, 2 on nugget")
    );
    assert!(h.app.offers(Cmd::Recover));
    h.key('v');
    let Mode::Dialog(Dialog::Confirm(c)) = &h.app.mode else {
        panic!("{:?}", h.app.mode)
    };
    assert_eq!(
        c.kind,
        ConfirmKind::Recover(vec![(HostId::Local, 3), (nugget(), 2)])
    );
    assert!(c.message.contains("(3 here, 2 on nugget)"), "{}", c.message);
    let fx = h.key('y');
    let r = requests(&fx);
    assert_eq!(r.len(), 2, "{fx:?}");
    assert_eq!(
        (&r[0].host, &r[0].action),
        (&HostId::Local, &Action::Recover { group: None })
    );
    assert_eq!(
        (&r[1].host, &r[1].action, &r[1].shown),
        (&nugget(), &Action::Recover { group: None }, &work_shown())
    );
    assert!(
        h.flash_now()
            .contains("recovering 5 session(s) (3 here, 2 on nugget)")
    );
    // progress and results name the machine
    h.app
        .update(Msg::Progress("recover: api Restarted: ok".into()), h.now);
    assert_eq!(h.flash_now(), "recover here: api Restarted: ok");
    h.app.update(
        Msg::Progress("recover on nugget: restarting 2 session(s)…".into()),
        h.now,
    );
    assert_eq!(h.flash_now(), "recover on nugget: restarting 2 session(s)…");
    h.done(
        r[0].req,
        Ok(ActionOk {
            message: Some("recover: 3 restarted".into()),
            ..ActionOk::default()
        }),
    );
    assert_eq!(h.flash_now(), "recover here: 3 restarted");
    // (a recover in flight there leaves it out of the next one)
    h.done(r[1].req, Ok(ActionOk::default()));
    // only another machine's: only there
    h.app.local.recover = RecoverSummary::default();
    assert_eq!(h.app.recover_where().as_deref(), Some("2 on nugget"));
    h.key('v');
    let fx = h.key('y');
    let r = requests(&fx);
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].host, nugget());
    // the machine goes: nothing of it counts
    h.nug_state(HostState::Lost);
    assert_eq!(h.app.recover_total(), 0);
    assert!(!h.app.offers(Cmd::Recover));
}

#[test]
fn recover_without_other_machines_is_as_before() {
    let mut h = H::new(three(), vec![]);
    h.app.local.recover = RecoverSummary {
        count: 2,
        after_server_exit: true,
    };
    h.key('v');
    let Mode::Dialog(Dialog::Confirm(c)) = &h.app.mode else {
        panic!()
    };
    assert!(
        c.message
            .starts_with("2 session(s) were running before the last server exit.")
    );
    let fx = h.key('y');
    assert_eq!(runs(&fx), vec![&Action::Recover { group: None }]);
    assert_eq!(h.flash_now(), "recovering 2 session(s)…");
    h.app
        .update(Msg::Progress("recover: api Restarted: ok".into()), h.now);
    assert_eq!(h.flash_now(), "recover: api Restarted: ok");
    h.done(
        req_of(&fx),
        Ok(ActionOk {
            message: Some("nothing to recover".into()),
            ..ActionOk::default()
        }),
    );
    assert_eq!(h.flash_now(), "nothing to recover");
}

#[test]
fn a_request_for_an_unknown_or_removed_machine_changes_nothing_here() {
    let (here, there) = both();
    let mut h = H::new(here, vec![group("work")]);
    h.nug_connected(work_shown(), &there);
    h.select_nug("getaway");
    let fx = h.key('x');
    let req = req_of(&fx);
    assert!(h.app.remove_host(&nugget()));
    let fx = h.done(
        req,
        Ok(ActionOk {
            select: Some("a".into()),
            attach: Some("a".into()),
            ..ActionOk::default()
        }),
    );
    assert!(sends(&fx).is_empty(), "{fx:?}");
    assert!(!fx.iter().any(|e| matches!(e, Effect::Attach(_))));
    assert!(h.app.local.pending.is_empty());
}

// ----- review findings ------------------------------------------------------------

fn l(v: &[&str]) -> GroupSelection {
    GroupSelection::Groups(v.iter().map(|s| (*s).to_string()).collect())
}

fn mv(g: &str) -> Action {
    Action::Move {
        id: "a".into(),
        group: Some(g.into()),
    }
}

impl H {
    /// Run `action` on nugget as a key would.
    fn run_nug(&mut self, action: Action) -> u64 {
        let mut fx = Vec::new();
        self.app.run(&nugget(), action, "x".into(), None, &mut fx)
    }

    fn nug_saved(&mut self, req: u64, groups: &GroupSelection, result: Result<String, String>) {
        self.app.update(
            Msg::HostGroupsSaved {
                req,
                host: "nugget".into(),
                groups: groups.clone(),
                result,
            },
            self.now,
        );
    }

    fn confirm(&self) -> &Confirm {
        match &self.app.mode {
            Mode::Dialog(Dialog::Confirm(c)) => c,
            m => panic!("no confirm: {m:?}"),
        }
    }
}

#[test]
fn deleting_a_shown_group_with_sessions_shows_the_ungrouped_ones() {
    let (here, there) = both();
    let mut h = H::new(here, vec![group("work")]);
    h.nug_connected(work_shown(), &there);
    h.select_nug_group();
    h.key('d');
    let fx = h.key('y');
    let fx = h.done(req_of(&fx), Ok(ActionOk::default()));
    let s = saves(&fx);
    assert_eq!(s.len(), 1, "{fx:?}");
    assert_eq!(s[0].2, &l(&[""]));
    let t = h.flash_now();
    assert!(
        t.contains("the ungrouped sessions of nugget shown here from now on"),
        "{t}"
    );
    // all groups, or a group without sessions: nothing more
    let (here, there) = both();
    let mut h = H::new(here, vec![group("work")]);
    h.nug_connected(l(&["work", "empty"]), &there);
    let req = h.run_nug(Action::DeleteGroup("empty".into()));
    assert_eq!(
        saves(&h.done(req, Ok(ActionOk::default())))[0].2,
        &l(&["work"])
    );
}

#[test]
fn a_follow_while_the_picker_is_open_is_kept_by_its_save() {
    let (here, there) = both();
    let mut h = H::new(here, vec![group("work")]);
    h.nug_connected(l(&["work", "old"]), &there);
    let r = h.run_nug(mv("x"));
    h.select_nug_host();
    h.key('p');
    let fx = h.done(r, Ok(ActionOk::default()));
    let (q, g) = (saves(&fx)[0].0, saves(&fx)[0].2.clone());
    assert_eq!(g, l(&["work", "old", "x"]));
    h.nug_saved(q, &g, Ok("cfg".into()));
    // still open; "old" (line 2) unticked
    assert!(matches!(h.app.mode, Mode::Dialog(Dialog::Groups(_))));
    h.code(KeyCode::Down);
    h.code(KeyCode::Down);
    h.key(' ');
    let fx = h.code(KeyCode::Enter);
    let s = saves(&fx);
    assert_eq!(s.len(), 1, "{fx:?}");
    assert_eq!(s[0].2, &l(&["work", "x"]));
}

#[test]
fn a_follow_while_a_picker_save_is_in_flight_builds_on_it() {
    let (here, there) = both();
    let mut h = H::new(here, vec![group("work")]);
    h.nug_connected(l(&["work", "old"]), &there);
    h.select_nug_host();
    h.key('p');
    h.code(KeyCode::Down);
    h.code(KeyCode::Down);
    h.key(' ');
    let fx = h.code(KeyCode::Enter);
    let (p, pg) = (saves(&fx)[0].0, saves(&fx)[0].2.clone());
    assert_eq!(pg, l(&["work"]));
    let r = h.run_nug(mv("x"));
    let fx = h.done(r, Ok(ActionOk::default()));
    let (q, g) = (saves(&fx)[0].0, saves(&fx)[0].2.clone());
    assert_eq!(g, l(&["work", "x"]));
    h.nug_saved(p, &pg, Ok("cfg".into()));
    h.nug_saved(q, &g, Ok("cfg".into()));
    assert_eq!(h.nug_link().groups, l(&["work", "x"]));
    // unchanged against that base: nothing to save
    h.select_nug_host();
    h.key('p');
    assert!(saves(&h.code(KeyCode::Enter)).is_empty());
    assert_eq!(h.app.mode, Mode::Normal);
}

#[test]
fn recover_runs_only_on_the_machines_the_confirm_showed() {
    let (here, there) = both();
    let mut h = H::new(here, vec![group("work")]);
    h.nug(work_shown());
    h.app.local.recover = RecoverSummary {
        count: 3,
        after_server_exit: false,
    };
    h.nug_state(HostState::Lost);
    h.key('v');
    assert_eq!(
        h.confirm().kind,
        ConfirmKind::Recover(vec![(HostId::Local, 3)])
    );
    h.nug_state(HostState::Connected);
    h.nug_fetched(&there, &[group("work")], 2);
    let fx = h.key('y');
    let r = requests(&fx);
    assert_eq!(r.len(), 1, "{fx:?}");
    assert!(r.iter().all(|r| r.host == HostId::Local), "{r:?}");
    assert_eq!(h.flash_now(), "recovering 3 session(s)…");
    // one shown that is no longer live: left out, and said
    h.done(r[0].req, Ok(ActionOk::default()));
    h.key('v');
    assert_eq!(
        h.confirm().kind,
        ConfirmKind::Recover(vec![(HostId::Local, 3), (nugget(), 2)])
    );
    h.nug_state(HostState::Lost);
    let fx = h.key('y');
    let r = requests(&fx);
    assert_eq!(r.len(), 1, "{fx:?}");
    assert_eq!(r[0].host, HostId::Local);
    let t = h.flash_now();
    assert!(t.contains("recovering 3 session(s)"), "{t}");
    assert!(
        t.contains("nugget is no longer connected: not recovered"),
        "{t}"
    );
}

#[test]
fn a_failed_follow_save_forgets_the_session_to_select() {
    let (here, there) = both();
    let mut h = H::new(here, vec![group("work")]);
    h.nug_connected(work_shown(), &there);
    h.select_nug("getaway");
    let r = h.run_nug(mv("play"));
    let fx = h.done(
        r,
        Ok(ActionOk {
            select: Some("new1".into()),
            ..ActionOk::default()
        }),
    );
    assert!(h.app.select_on_appear.is_some());
    let q = saves(&fx)[0].0;
    h.nug_saved(q, &l(&["work", "play"]), Err("read-only".into()));
    assert_eq!(h.app.select_on_appear, None);
    // a later answer that lists it leaves the cursor where it was
    let mut there = there.clone();
    there.push(sess("new1", "x", Some("work"), Status::Idle));
    h.nug_fetched(&there, &[group("work")], 0);
    assert_eq!(
        h.app.selected_session_key(),
        Some(SessionKey::new(nugget(), "a"))
    );
}

#[test]
fn a_failed_save_followed_by_one_in_flight_does_not_say_not_shown() {
    let (here, there) = both();
    let mut h = H::new(here, vec![group("work")]);
    h.nug_connected(work_shown(), &there);
    let r1 = h.run_nug(mv("x"));
    let r2 = h.run_nug(mv("y"));
    let s1 = h.done(r1, Ok(ActionOk::default()));
    let s2 = h.done(r2, Ok(ActionOk::default()));
    let (q1, q2) = (saves(&s1)[0].0, saves(&s2)[0].0);
    h.nug_saved(q1, &l(&["work", "x"]), Err("busy".into()));
    let t = h.flash_now();
    assert!(t.contains("groups of nugget not saved: busy"), "{t}");
    assert!(!t.contains("not shown here"), "{t}");
    // the last one failing: said
    h.nug_saved(q2, &l(&["work", "x", "y"]), Err("busy".into()));
    assert!(h.flash_now().contains("group 'y' is not shown here"));
}

#[test]
fn recover_again_while_one_runs_leaves_that_machine_out() {
    let (here, there) = both();
    let mut h = H::new(here, vec![group("work")]);
    h.nug_connected(work_shown(), &there);
    h.app.local.recover = RecoverSummary {
        count: 3,
        after_server_exit: false,
    };
    h.key('v');
    let fx = h.key('y');
    assert_eq!(requests(&fx).len(), 1);
    // still counted (no new answer): not again
    let fx = h.key('v');
    assert!(requests(&fx).is_empty());
    assert_eq!(h.app.mode, Mode::Normal);
    assert!(
        h.flash_now().contains("a recover is already running"),
        "{}",
        h.flash_now()
    );
    // another machine with some: only that one
    h.nug_fetched(&there, &[group("work")], 2);
    h.key('v');
    assert_eq!(h.confirm().kind, ConfirmKind::Recover(vec![(nugget(), 2)]));
    let fx = h.key('y');
    let r = requests(&fx);
    assert_eq!(r.len(), 1, "{fx:?}");
    assert_eq!(r[0].host, nugget());
}

/// Confirm start-and-attach of the stopped session selected; its request.
fn start_attach(h: &mut H) -> u64 {
    h.code(KeyCode::Enter);
    assert!(matches!(h.confirm().kind, ConfirmKind::StartAttach(_)));
    req_of(&h.key('y'))
}

fn attached(fx: &[Effect]) -> bool {
    fx.iter().any(|e| matches!(e, Effect::Attach(_)))
}

#[test]
fn a_late_start_and_attach_never_takes_over_what_the_user_does_now() {
    let attach = |id: &str| {
        Ok(ActionOk {
            attach: Some(id.into()),
            ..ActionOk::default()
        })
    };
    // another machine: the filter opened meanwhile
    let (here, there) = both();
    let mut h = H::new(here, vec![group("work")]);
    h.nug_connected(work_shown(), &there);
    h.select_nug("cold");
    let r = start_attach(&mut h);
    h.key('/');
    let fx = h.done(r, attach("b"));
    assert!(!attached(&fx), "{fx:?}");
    assert!(matches!(h.app.mode, Mode::Filter(_)), "{:?}", h.app.mode);
    let t = h.flash_now();
    assert!(
        t.contains("'cold' on nugget started; Enter attaches"),
        "{t}"
    );
    // another row selected meanwhile
    h.code(KeyCode::Esc);
    h.select_nug("cold");
    let r = start_attach(&mut h);
    h.select_nug("getaway");
    let fx = h.done(r, attach("b"));
    assert!(!attached(&fx), "{fx:?}");
    assert!(h.flash_now().contains("Enter attaches"));
    // this machine: a rename prompt opened meanwhile
    let mut h = H::new(three(), vec![]);
    h.select_title("gamma");
    let r = start_attach(&mut h);
    h.select_title("alpha");
    h.select_title("gamma");
    h.key('R');
    let fx = h.done(r, attach("c"));
    assert!(!attached(&fx), "{fx:?}");
    assert!(matches!(h.app.mode, Mode::Dialog(Dialog::Rename(_))));
    assert_eq!(h.flash_now(), "'gamma' started; Enter attaches");
    // nothing changed meanwhile: attached
    h.code(KeyCode::Esc);
    let r = start_attach(&mut h);
    let fx = h.done(r, attach("c"));
    assert!(fx.contains(&Effect::Attach(SessionKey::local("c"))));
}

#[test]
fn disconnecting_under_a_running_action_asks_first() {
    let (here, there) = both();
    let mut h = H::new(here, vec![group("work")]);
    h.nug_connected(work_shown(), &there);
    h.select_nug("getaway");
    let r = req_of(&h.key('x'));
    h.select_nug_host();
    let fx = h.key('C');
    assert!(
        !sends(&fx).iter().any(|(_, c)| **c == HostCmd::Disconnect),
        "{fx:?}"
    );
    let c = h.confirm();
    assert_eq!(c.kind, ConfirmKind::Disconnect(nugget()));
    assert!(!c.default_yes);
    assert!(
        c.message
            .contains("An action on nugget is still running (stop getaway)"),
        "{}",
        c.message
    );
    // Enter: no
    assert!(sends(&h.code(KeyCode::Enter)).is_empty());
    assert_eq!(h.app.mode, Mode::Normal);
    h.key('C');
    let fx = h.key('y');
    assert!(
        sends(&fx).contains(&("nugget", &HostCmd::Disconnect)),
        "{fx:?}"
    );
    // nothing in flight: at once
    h.done(r, Ok(ActionOk::default()));
    let fx = h.key('C');
    assert!(
        sends(&fx).contains(&("nugget", &HostCmd::Disconnect)),
        "{fx:?}"
    );
}

#[test]
fn confirming_a_disconnect_after_the_connection_was_lost_says_so_and_sends_nothing() {
    let (here, there) = both();
    let mut h = H::new(here, vec![group("work")]);
    h.nug_connected(work_shown(), &there);
    h.select_nug("getaway");
    h.key('x');
    h.select_nug_host();
    h.key('C');
    assert_eq!(h.confirm().kind, ConfirmKind::Disconnect(nugget()));
    h.nug_state(HostState::Lost);
    h.app.flash = None;
    let fx = h.key('y');
    assert!(sends(&fx).is_empty(), "{fx:?}");
    assert_eq!(h.app.mode, Mode::Normal);
    let t = h.flash_now();
    assert!(
        t.contains("nugget") && t.contains("connection") && t.contains("lost"),
        "{t}"
    );
    // a machine never connected, and one that failed without a connection
    for state in [
        HostState::NotConnected,
        HostState::Failed(Failure {
            problem: Problem::Unreachable,
            detail: "no route".into(),
            connection_open: false,
        }),
    ] {
        h.nug_state(HostState::Connected);
        h.key('C');
        h.nug_state(state.clone());
        h.app.flash = None;
        let fx = h.key('y');
        assert!(sends(&fx).is_empty(), "{state:?}: {fx:?}");
        assert!(
            h.flash_now().contains("nugget"),
            "{state:?}: {}",
            h.flash_now()
        );
    }
}

#[test]
fn confirms_name_the_machine_of_another_machines_row() {
    let here = vec![sess("a", "getaway", Some("herald"), Status::Stopped)];
    let there = vec![sess("a", "getaway", Some("herald"), Status::Stopped)];
    let mut h = H::new(here, vec![group("herald")]);
    h.nug(l(&["herald"]));
    h.nug_state(HostState::Connected);
    h.nug_fetched(&there, &[group("herald")], 0);
    h.select_nug("getaway");
    h.key('d');
    assert_eq!(
        h.confirm().message,
        "Delete 'getaway' on nugget? Its data is removed."
    );
    h.code(KeyCode::Esc);
    h.code(KeyCode::Enter);
    assert_eq!(
        h.confirm().message,
        "'getaway' on nugget is stopped. Start it and attach?"
    );
    h.code(KeyCode::Esc);
    h.select_nug_group();
    h.key('d');
    assert_eq!(
        h.confirm().message,
        "Delete the group 'herald' on nugget? Its 1 session(s) are kept and become ungrouped."
    );
    h.code(KeyCode::Esc);
    // this machine's: as always
    h.select_row(|r| matches!(r, Row::Session { host, .. } if host.is_local()));
    h.key('d');
    assert_eq!(
        h.confirm().message,
        "Delete 'getaway'? Its data is removed."
    );
    h.code(KeyCode::Esc);
    h.code(KeyCode::Enter);
    assert_eq!(
        h.confirm().message,
        "'getaway' is stopped. Start it and attach?"
    );
    h.code(KeyCode::Esc);
    h.select_row(|r| matches!(r, Row::Group { host, .. } if host.is_local()));
    h.key('d');
    assert_eq!(
        h.confirm().message,
        "Delete the group 'herald'? Its 1 session(s) are kept and become ungrouped."
    );
    assert_eq!(on_machine(&HostId::Local), "");
    assert_eq!(on_machine(&nugget()), " on nugget");
}

#[test]
fn quitting_saves_the_groups_an_action_in_flight_would_show() {
    let quits: [fn(&mut H) -> Vec<Effect>; 3] = [
        |h| h.app.update(Msg::Signal(15), h.now),
        |h| h.ctrl('c'),
        |h| h.key('q'),
    ];
    for (i, quit) in quits.iter().enumerate() {
        let (here, there) = both();
        let mut h = H::new(here, vec![group("work")]);
        h.nug_connected(work_shown(), &there);
        h.run_nug(mv("newg"));
        let fx = quit(&mut h);
        let s = saves(&fx);
        assert_eq!(s.len(), 1, "{i}: {fx:?}");
        assert_eq!(s[0].2, &l(&["work", "newg"]), "{i}");
        let at = |want: fn(&Effect) -> bool| fx.iter().position(want).unwrap();
        assert!(
            at(|e| matches!(e, Effect::Host(HostEffect::SaveGroups { .. })))
                < at(|e| *e == Effect::Quit),
            "{i}: {fx:?}"
        );
    }
    // a rename: both names; a delete of a group with sessions: its name
    // and the ungrouped sessions
    let (here, there) = both();
    let mut h = H::new(here, vec![group("work")]);
    h.nug_connected(work_shown(), &there);
    h.run_nug(Action::RenameGroup {
        from: Some("work".into()),
        to: "w2".into(),
    });
    h.run_nug(Action::DeleteGroup("work".into()));
    let fx = h.key('q');
    let s = saves(&fx);
    assert_eq!(s.len(), 1, "{fx:?}");
    assert_eq!(s[0].2, &l(&["work", "w2", ""]));
    // nothing in flight: only the quit
    let (here, there) = both();
    let mut h = H::new(here, vec![group("work")]);
    h.nug_connected(work_shown(), &there);
    assert_eq!(h.key('q'), vec![Effect::Quit]);
}

#[test]
fn a_request_behind_another_on_its_machine_says_it_is_queued() {
    let (here, there) = both();
    let mut h = H::new(here, vec![group("work")]);
    h.nug_connected(work_shown(), &there);
    h.select_nug("getaway");
    h.key('x');
    h.select_nug("cold");
    h.key('s');
    assert_eq!(h.flash_now(), "queued on nugget behind stop getaway");
    // this machine's
    h.select_title("alpha");
    h.key('x');
    assert_ne!(h.flash_now(), "queued behind stop alpha");
    h.select_title("beta");
    h.key('s');
    assert_eq!(h.flash_now(), "queued behind stop alpha");
}

#[test]
fn a_vanished_block_under_a_filter_leaves_the_selection_on_a_session_row() {
    let mut h = H::new(three(), vec![]);
    h.nug(GroupSelection::All);
    assert!(h.app.add_remote("zulu", "zulu", GroupSelection::All, None));
    let zulu_ev = |h: &mut H, kind: HostEventKind| {
        h.app.update(
            Msg::host_event(HostEvent {
                host: "zulu".into(),
                kind,
            }),
            h.now,
        )
    };
    let cached = vec![sess("z1", "zed", None, Status::Waiting)];
    zulu_ev(
        &mut h,
        HostEventKind::Cached(Box::new(crate::core::hosts::Cached {
            snapshot: snap(&cached, &[], 0),
            saved_ms: WALL0 - 60_000,
            age: Duration::from_secs(60),
            clock: None,
        })),
    );
    h.nug_state(HostState::Connected);
    let mut there = vec![sess("n1", "waiter", None, Status::Waiting)];
    h.nug_fetched(&there, &[], 0);
    if matches!(h.app.mode, Mode::Dialog(_)) {
        h.code(KeyCode::Esc);
    }
    h.app.status_filter = Some(Status::Waiting);
    h.app.rebuild(None, Fallback::FirstSession);
    h.select_nug("waiter");
    there[0].status = Status::Running;
    h.nug_fetched(&there, &[], 0);
    // (nugget's block went with its machine row: the index is zulu's session)
    assert_eq!(h.selected(), "zed", "{:?}", h.titles());
    // Enter there starts no login
    let fx = h.code(KeyCode::Enter);
    assert!(
        !sends(&fx).iter().any(|(_, c)| **c == HostCmd::Connect),
        "{fx:?}"
    );
    assert!(h.flash_now().contains("zulu"), "{}", h.flash_now());
}

#[test]
fn the_pickers_own_changes_apply_to_any_base() {
    let link = |groups: GroupSelection| {
        let mut k = Link::new("nugget", groups);
        k.all_groups = ["a", "b"]
            .iter()
            .map(|n| GroupCount {
                name: (*n).into(),
                sessions: 1,
                archived: 0,
            })
            .collect();
        k
    };
    // all groups, one unticked: the others
    let all = GroupSelection::All;
    let mut p = GroupPicker::new(nugget(), &link(all.clone()), &all, false);
    p.selected = 1;
    p.toggle();
    assert_eq!(p.edited(&all), l(&["b"]));
    // nothing changed: the base, whatever it is (on nothing chosen yet it
    // is no group, but Enter on an untouched picker saves nothing at all)
    let p = GroupPicker::new(nugget(), &link(all.clone()), &all, false);
    assert!(p.untouched());
    for base in [all.clone(), l(&["x"])] {
        assert_eq!(p.edited(&base), base.clone(), "{base:?}");
    }
    assert_eq!(p.edited(&GroupSelection::Nothing), l(&[]));
    // "all" ticked: all, whatever the base became
    let mut p = GroupPicker::new(nugget(), &link(l(&["a"])), &l(&["a"]), false);
    p.selected = 0;
    p.toggle();
    assert_eq!(p.edited(&l(&["a", "z"])), GroupSelection::All);
    // a new base keeps the user's ticks; a group only the base has is listed
    let mut p = GroupPicker::new(nugget(), &link(l(&["a"])), &l(&["a"]), false);
    p.selected = 2;
    p.toggle();
    p.rebase(&l(&["a", "z"]));
    let ticked: Vec<(&str, bool)> = p
        .lines
        .iter()
        .map(|x| (x.name.as_str(), x.checked))
        .collect();
    assert_eq!(ticked, vec![("a", true), ("b", true), ("z", true)]);
    assert_eq!(p.edited(&l(&["a", "z"])), l(&["a", "z", "b"]));
}

#[test]
fn a_delete_adds_the_ungrouped_sessions_once_and_a_quit_builds_on_nothing_chosen() {
    use remote::Follow;
    let gone = Follow::Remove {
        name: "w".into(),
        had_sessions: true,
    };
    assert_eq!(gone.apply(&l(&["w", ""])), Some(l(&[""])));
    assert_eq!(gone.apply(&l(&["", "w"])), Some(l(&[""])));
    assert_eq!(gone.apply(&GroupSelection::Nothing), None);
    assert_eq!(gone.superset(&l(&["w"])), Some(l(&["w", ""])));
    assert_eq!(gone.superset(&l(&["w", ""])), None);
    assert_eq!(gone.superset(&l(&["x"])), None);
    assert_eq!(gone.superset(&GroupSelection::Nothing), None);
    assert_eq!(gone.superset(&GroupSelection::All), None);
    let empty = Follow::Remove {
        name: "w".into(),
        had_sessions: false,
    };
    assert_eq!(empty.superset(&l(&["w"])), None);
    let add = Follow::Add("g".into());
    assert_eq!(add.superset(&GroupSelection::Nothing), Some(l(&["g"])));
    assert_eq!(add.superset(&GroupSelection::All), None);
    // nothing chosen there: a quit saves the group the add makes
    let mut h = H::new(three(), vec![]);
    h.nug_connected(GroupSelection::Nothing, &[]);
    h.run_nug(mv("g"));
    h.run_nug(mv("h"));
    let fx = h.key('q');
    assert_eq!(saves(&fx).len(), 1, "{fx:?}");
    assert_eq!(saves(&fx)[0].2, &l(&["g", "h"]));
    assert_eq!(fx.last(), Some(&Effect::Quit));
}

// ----- a failure that may have been carried out -----------------------------------

/// What nugget says when `launch` may have created the session.
const MAYBE: &str = "nugget: tmux: no server; nugget may have created the session before the \
                     start failed: look at its list before you repeat it";

/// Nugget connected, showing `work`.
fn nug_work() -> H {
    let (here, there) = both();
    let mut h = H::new(here, vec![group("work")]);
    h.nug_connected(work_shown(), &there);
    h
}

impl H {
    /// Open the dialog of `open` (`n`: a new session, a path typed;
    /// `F`: a fork) on getaway of nugget and confirm it: its request,
    /// with the dialog waiting for it.
    fn send_from_dialog(&mut self, open: char) -> u64 {
        self.select_nug("getaway");
        self.key(open);
        if open == 'n' {
            self.code(KeyCode::Tab);
            assert_eq!(self.new_form().focus, NewField::Path);
            self.code(KeyCode::End);
            self.typ("/sub");
        }
        let fx = self.code(KeyCode::Enter);
        let r = requests(&fx);
        assert_eq!(r.len(), 1, "{open}: {fx:?}");
        assert_eq!(r[0].host, nugget());
        assert_eq!(self.app.mode.dialog_busy(), Some(r[0].req), "{open}");
        r[0].req
    }

    /// The error shown in the open dialog.
    fn dialog_error(&self) -> Option<String> {
        match &self.app.mode {
            Mode::Dialog(Dialog::New(f)) => f.error.clone(),
            Mode::Dialog(Dialog::Fork(f)) => f.error.clone(),
            Mode::Dialog(Dialog::Rename(p) | Dialog::Move(p) | Dialog::RenameGroup(p)) => {
                p.error.clone()
            }
            m => panic!("no dialog with an error: {m:?}"),
        }
    }
}

impl Mode {
    fn dialog_busy(&self) -> Option<u64> {
        match self {
            Mode::Dialog(d) => d.busy(),
            _ => None,
        }
    }
}

/// Review G1: a new session or a fork that may have been made there
/// closes its dialog (Enter would make a second one) and says so on the
/// status line.
#[test]
fn g1_a_new_session_or_fork_that_may_have_been_made_closes_its_dialog() {
    for open in ['n', 'F'] {
        let mut h = nug_work();
        let req = h.send_from_dialog(open);
        let fx = h.done(req, Err(ActionFailed::maybe_done(MAYBE)));
        assert_eq!(h.app.mode, Mode::Normal, "{open}");
        let t = h.flash_now();
        assert!(t.contains(&format!(" failed: {MAYBE}")), "{open}: {t}");
        assert_eq!(
            h.app.flash.as_ref().map(|f| f.level),
            Some(Level::Error),
            "{open}"
        );
        assert!(
            sends(&fx).contains(&("nugget", &HostCmd::Refresh)),
            "{open}"
        );
    }
}

/// Review G1, the other cases: nothing done keeps the dialog with its
/// error (Enter sends it again); a rename that may have been done is
/// safe to send again and stays too.
#[test]
fn g1_a_failure_that_did_nothing_or_is_safe_to_repeat_keeps_the_dialog() {
    for open in ['n', 'F'] {
        let mut h = nug_work();
        let req = h.send_from_dialog(open);
        h.done(
            req,
            Err(ActionFailed::not_done("nugget: no such directory")),
        );
        assert_eq!(
            h.dialog_error().as_deref(),
            Some("nugget: no such directory"),
            "{open}"
        );
        let fx = h.code(KeyCode::Enter);
        assert_eq!(requests(&fx).len(), 1, "{open}: {fx:?}");
    }
    let mut h = nug_work();
    h.select_nug("getaway");
    h.key('R');
    h.typ("2");
    let fx = h.code(KeyCode::Enter);
    let cut = "ssh run to nugget timed out after 1000 ms (killed); nugget may still have carried \
               out `rename`: look at its list before you repeat it";
    h.done(req_of(&fx), Err(ActionFailed::maybe_done(cut)));
    assert!(
        matches!(h.app.mode, Mode::Dialog(Dialog::Rename(_))),
        "{:?}",
        h.app.mode
    );
    assert_eq!(h.dialog_error().as_deref(), Some(cut));
}

fn add_in(g: &str) -> Action {
    Action::Add(AddRequest {
        path: "~/code/api".into(),
        title: None,
        group: Some(g.into()),
        tool: "claude".into(),
        account: None,
        start: true,
        parent: None,
    })
}

/// Review D4: after a failure that may have been carried out, the groups
/// shown follow as far as they would at a quit (a rename keeps the old
/// name, a delete keeps the name and adds the ungrouped sessions its
/// sessions may now be); a failure that did nothing changes nothing.
#[test]
fn d4_a_failure_that_may_have_been_carried_out_still_shows_its_group() {
    let mut h = nug_work();
    let req = h.run_nug(add_in("play"));
    let fx = h.done(req, Err(ActionFailed::maybe_done(MAYBE)));
    let s = saves(&fx);
    assert_eq!(s.len(), 1, "{fx:?}");
    assert_eq!((s[0].1, s[0].2), ("nugget", &l(&["work", "play"])));
    let t = h.flash_now();
    assert!(
        t.contains(MAYBE) && t.contains("group 'play' of nugget shown here from now on"),
        "{t}"
    );
    assert_eq!(h.app.flash.as_ref().map(|f| f.level), Some(Level::Error));

    // a group rename: both names
    let mut h = nug_work();
    let req = h.run_nug(Action::RenameGroup {
        from: Some("work".into()),
        to: "w2".into(),
    });
    let fx = h.done(req, Err(ActionFailed::maybe_done("cut off")));
    let s = saves(&fx);
    assert_eq!(s.len(), 1, "{fx:?}");
    assert_eq!(s[0].2, &l(&["work", "w2"]));

    // a delete: the name stays, its sessions stay shown ungrouped (more in
    // a_delete_that_may_have_been_carried_out_keeps_its_sessions_shown)
    let mut h = nug_work();
    let req = h.run_nug(Action::DeleteGroup("work".into()));
    let fx = h.done(req, Err(ActionFailed::maybe_done("cut off")));
    assert_eq!(saves(&fx)[0].2, &l(&["work", ""]), "{fx:?}");

    // a move from its dialog: the dialog stays (safe to send again) and
    // says it too
    let mut h = nug_work();
    h.select_nug("getaway");
    h.key('m');
    h.typ("x");
    let fx = h.code(KeyCode::Enter);
    let r = requests(&fx);
    assert!(
        matches!(&r[0].action, Action::Move { group: Some(g), .. } if g == "workx"),
        "{r:?}"
    );
    let fx = h.done(r[0].req, Err(ActionFailed::maybe_done("cut off")));
    assert_eq!(saves(&fx)[0].2, &l(&["work", "workx"]));
    assert_eq!(
        h.dialog_error().as_deref(),
        Some("cut off (group 'workx' of nugget shown here from now on)")
    );

    // nothing done: nothing
    let mut h = nug_work();
    let req = h.run_nug(add_in("play"));
    let fx = h.done(
        req,
        Err(ActionFailed::not_done("nugget: no such directory")),
    );
    assert!(saves(&fx).is_empty(), "{fx:?}");
    assert_eq!(h.flash_now(), "x failed: nugget: no such directory");
}

/// A group delete that may have been carried out there ungrouped its
/// sessions: they stay shown (the ungrouped sessions are added, the name
/// stays), as at a quit with the delete in flight.
#[test]
fn a_delete_that_may_have_been_carried_out_keeps_its_sessions_shown() {
    let mut h = nug_work();
    let req = h.run_nug(Action::DeleteGroup("work".into()));
    let fx = h.done(req, Err(ActionFailed::maybe_done("cut off")));
    let s = saves(&fx);
    assert_eq!(s.len(), 1, "{fx:?}");
    assert_eq!((s[0].1, s[0].2), ("nugget", &l(&["work", ""])));
    let t = h.flash_now();
    assert!(
        t.contains("cut off")
            && t.contains("the ungrouped sessions of nugget shown here from now on"),
        "{t}"
    );

    // a group without sessions: nothing to keep shown
    let (here, there) = both();
    let mut h = H::new(here, vec![group("work")]);
    h.nug_connected(l(&["work", "empty"]), &there);
    let req = h.run_nug(Action::DeleteGroup("empty".into()));
    let fx = h.done(req, Err(ActionFailed::maybe_done("cut off")));
    assert!(saves(&fx).is_empty(), "{fx:?}");

    // the ungrouped sessions already shown: nothing
    let (here, there) = both();
    let mut h = H::new(here, vec![group("work")]);
    h.nug_connected(l(&["work", ""]), &there);
    let req = h.run_nug(Action::DeleteGroup("work".into()));
    let fx = h.done(req, Err(ActionFailed::maybe_done("cut off")));
    assert!(saves(&fx).is_empty(), "{fx:?}");

    // nothing done: nothing
    let mut h = nug_work();
    let req = h.run_nug(Action::DeleteGroup("work".into()));
    let fx = h.done(
        req,
        Err(ActionFailed::not_done("nugget: no group named 'work'")),
    );
    assert!(saves(&fx).is_empty(), "{fx:?}");

    // in flight at a quit: the same
    let mut h = nug_work();
    h.run_nug(Action::DeleteGroup("work".into()));
    let fx = h.key('q');
    let s = saves(&fx);
    assert_eq!(s.len(), 1, "{fx:?}");
    assert_eq!(s[0].2, &l(&["work", ""]));
    assert_eq!(fx.last(), Some(&Effect::Quit));
}

// ----- review round 3 ---------------------------------------------------------------

impl H {
    /// The open group picker.
    fn nug_picker(&self) -> &GroupPicker {
        match &self.app.mode {
            Mode::Dialog(Dialog::Groups(p)) => p,
            m => panic!("no group picker: {m:?}"),
        }
    }
}

/// The view states stored: (key, value).
fn views(fx: &[Effect]) -> Vec<(&str, &str)> {
    fx.iter()
        .filter_map(|e| match e {
            Effect::Host(HostEffect::SaveView { key, value }) => {
                Some((key.as_str(), value.as_str()))
            }
            _ => None,
        })
        .collect()
}

/// Review E1: a follow save that failed (none after it in flight) takes
/// its group out of an open picker of that machine, so that what the
/// picker ticks is what Enter saves.
#[test]
fn e1_a_failed_follow_save_unticks_its_group_in_the_open_picker() {
    let mut h = nug_work();
    let r = h.run_nug(mv("play"));
    let fx = h.done(r, Ok(ActionOk::default()));
    let (q, g) = (saves(&fx)[0].0, saves(&fx)[0].2.clone());
    assert_eq!(g, l(&["work", "play"]));
    h.select_nug_host();
    h.key('p');
    assert_eq!(h.nug_picker().selection(), l(&["work", "play"]));
    h.nug_saved(q, &g, Err("read-only".into()));
    assert!(h.flash_now().contains("group 'play' is not shown here"));
    assert_eq!(h.nug_picker().selection(), l(&["work"]));
    // still listed (it may exist there), so it can be ticked again
    assert!(h.nug_picker().lines.iter().any(|x| x.name == "play"));
    // ticking it and Enter saves it
    h.code(KeyCode::End);
    h.key(' ');
    let fx = h.code(KeyCode::Enter);
    assert_eq!(saves(&fx).len(), 1, "{fx:?}");
    assert_eq!(saves(&fx)[0].2, &l(&["work", "play"]));
}

/// The picker of nugget showing `work` and `old`, `old` unticked and
/// saved (its request), then a move to `x` answered Ok (the follow's
/// request, built on the picker's save).
fn picker_save_then_follow(h: &mut H) -> (u64, u64) {
    let (here, there) = both();
    *h = H::new(here, vec![group("work")]);
    h.nug_connected(l(&["work", "old"]), &there);
    h.select_nug_host();
    h.key('p');
    h.code(KeyCode::Down);
    h.code(KeyCode::Down);
    h.key(' ');
    let fx = h.code(KeyCode::Enter);
    let (p, pg) = (saves(&fx)[0].0, saves(&fx)[0].2.clone());
    assert_eq!(pg, l(&["work"]));
    let r = h.run_nug(mv("x"));
    let fx = h.done(r, Ok(ActionOk::default()));
    let (f, fg) = (saves(&fx)[0].0, saves(&fx)[0].2.clone());
    assert_eq!(fg, l(&["work", "x"]));
    (p, f)
}

/// Review E2: the picker's save failed while a follow built on it is in
/// flight: the text says that the later save includes the changes (it
/// does: every save builds on the last wanted selection).
#[test]
fn e2_a_failed_picker_save_says_the_save_in_flight_includes_its_changes() {
    let mut h = H::new(vec![], vec![]);
    let (p, f) = picker_save_then_follow(&mut h);
    h.nug_saved(p, &l(&["work"]), Err("disk full".into()));
    let e = h.nug_picker().error.clone().unwrap_or_default();
    assert_eq!(
        e,
        "groups of nugget not saved: disk full; the save in flight after it includes these changes"
    );
    // it shows what is in flight
    assert_eq!(h.nug_picker().selection(), l(&["work", "x"]));
    h.code(KeyCode::Esc);
    h.nug_saved(f, &l(&["work", "x"]), Ok("cfg".into()));
    assert_eq!(h.nug_link().groups, l(&["work", "x"]));
    // the picker closed before the answer: the status line says it
    let mut h = H::new(vec![], vec![]);
    let (p, _) = picker_save_then_follow(&mut h);
    h.code(KeyCode::Esc);
    h.nug_saved(p, &l(&["work"]), Err("disk full".into()));
    assert!(
        h.flash_now()
            .contains("not saved: disk full; the save in flight after it includes these changes"),
        "{}",
        h.flash_now()
    );
    // nothing in flight after it: as before
    let (here, there) = both();
    let mut h = H::new(here, vec![group("work")]);
    h.nug_connected(l(&["work", "old"]), &there);
    h.select_nug_host();
    h.key('p');
    h.code(KeyCode::Down);
    h.code(KeyCode::Down);
    h.key(' ');
    let p = saves(&h.code(KeyCode::Enter))[0].0;
    h.nug_saved(p, &l(&["work"]), Err("disk full".into()));
    assert_eq!(
        h.nug_picker().error.as_deref(),
        Some("groups of nugget not saved: disk full")
    );
}

/// Review E1 with E2: the picker's save fails, then the follow built on
/// it fails too: the picker falls back to what is saved, the user's own
/// change still applied, and Enter saves it again.
#[test]
fn e1_e2_both_saves_failing_keep_the_users_change_for_the_next_enter() {
    let mut h = H::new(vec![], vec![]);
    let (p, f) = picker_save_then_follow(&mut h);
    h.nug_saved(p, &l(&["work"]), Err("disk full".into()));
    h.nug_saved(f, &l(&["work", "x"]), Err("disk full".into()));
    assert!(h.flash_now().contains("group 'x' is not shown here"));
    // saved: work and old; the user unticked old
    assert_eq!(h.nug_link().groups, l(&["work", "old"]));
    assert_eq!(h.nug_picker().selection(), l(&["work"]));
    let fx = h.code(KeyCode::Enter);
    assert_eq!(saves(&fx).len(), 1, "{fx:?}");
    assert_eq!(saves(&fx)[0].2, &l(&["work"]));
}

/// Review E3: renaming or deleting a folded group of another machine
/// stores its view state, so that the fold follows the name after a
/// restart; this machine's groups keep theirs in the database.
#[test]
fn e3_renaming_or_deleting_a_folded_group_there_stores_the_view() {
    let fold = |h: &mut H| {
        h.app
            .world_mut(&nugget())
            .unwrap()
            .collapsed
            .insert(Some("work".into()));
    };
    let mut h = nug_work();
    fold(&mut h);
    let req = h.run_nug(Action::RenameGroup {
        from: Some("work".into()),
        to: "w2".into(),
    });
    let fx = h.done(req, Ok(ActionOk::default()));
    let v = views(&fx);
    assert_eq!(v.len(), 1, "{fx:?}");
    assert_eq!(v[0].0, "tui.host.nugget");
    assert_eq!(
        parse_view(v[0].1).1,
        HashSet::from([Some("w2".to_string())])
    );
    // a delete: nothing folded any more
    let mut h = nug_work();
    fold(&mut h);
    let req = h.run_nug(Action::DeleteGroup("work".into()));
    let fx = h.done(req, Ok(ActionOk::default()));
    let v = views(&fx);
    assert_eq!(v.len(), 1, "{fx:?}");
    assert!(parse_view(v[0].1).1.is_empty(), "{}", v[0].1);
    // this machine: nothing stored for a machine
    let mut h = H::new(three(), vec![group("work")]);
    h.nug_connected(work_shown(), &[]);
    h.app
        .world_mut(&HostId::Local)
        .unwrap()
        .collapsed
        .insert(Some("work".into()));
    let mut fx = Vec::new();
    let req = h.app.run(
        &HostId::Local,
        Action::RenameGroup {
            from: Some("work".into()),
            to: "w2".into(),
        },
        "x".into(),
        None,
        &mut fx,
    );
    let fx = h.done(req, Ok(ActionOk::default()));
    assert!(views(&fx).is_empty(), "{fx:?}");
}

/// Review L1: a start-and-attach answered after the machine was lost
/// attaches nothing and says why.
#[test]
fn l1_a_start_and_attach_answered_after_the_machine_went_away_does_not_attach() {
    let mut h = nug_work();
    h.select_nug("cold");
    let r = start_attach(&mut h);
    h.nug_state(HostState::Lost);
    assert_eq!(h.app.mode, Mode::Normal);
    let fx = h.done(
        r,
        Ok(ActionOk {
            attach: Some("b".into()),
            ..ActionOk::default()
        }),
    );
    assert!(!attached(&fx), "{fx:?}");
    let t = h.flash_now();
    assert_eq!(
        t, "'cold' on nugget started; the connection to nugget was lost: C connects",
        "{t}"
    );
}

// ----- dialogs, questions and answers when their machine changes ---------------

/// Every dialog and question that can be open on nugget's rows: the keys
/// that open it from the row they need, the session (or group, or machine)
/// row to select first.
const OPENERS: [&str; 11] = ["d", "R", "m", "F", "n", "Enter", "gd", "gR", "C", "p", "v"];

/// Nugget connected with `both()`, the dialog `open` open on its row.
fn open_on_nugget(open: &str) -> H {
    let (here, there) = both();
    let mut h = H::new(here, vec![group("work")]);
    h.nug_connected(work_shown(), &there);
    if open == "v" {
        h.nug_fetched(&there, &[group("work")], 2);
    }
    h.select_nug(if open == "Enter" { "cold" } else { "getaway" });
    if open == "C" {
        // (asks only with an action running there)
        h.key('x');
    }
    if open.starts_with('g') {
        h.select_nug_group();
    }
    if open == "C" || open == "p" {
        h.select_nug_host();
    }
    match open {
        "Enter" => h.code(KeyCode::Enter),
        o => h.key(o.chars().last().unwrap()),
    };
    assert!(
        matches!(h.app.mode, Mode::Dialog(_)),
        "{open}: {:?}",
        h.app.mode
    );
    h.app.flash = None;
    h
}

/// Answer the open dialog: y, then Enter if it is still open.
fn answer(h: &mut H) -> Vec<Effect> {
    let mut fx = h.key('y');
    if matches!(h.app.mode, Mode::Dialog(_)) {
        fx.extend(h.code(KeyCode::Enter));
    }
    fx
}

/// Nothing was sent for nugget, and the dialog (if still open) or the
/// status line says why.
fn assert_nothing_sent_and_said(h: &H, fx: &[Effect], open: &str, why: &str) {
    let reqs: Vec<_> = requests(fx).iter().map(|r| (&r.host, &r.action)).collect();
    assert!(reqs.is_empty(), "{open}: {reqs:?}");
    assert!(
        !sends(fx).iter().any(|(_, c)| **c != HostCmd::Folded(true)),
        "{open}: {fx:?}"
    );
    assert!(saves(fx).is_empty(), "{open}: {fx:?}");
    let said = match &h.app.mode {
        Mode::Dialog(Dialog::Rename(p) | Dialog::Move(p) | Dialog::RenameGroup(p)) => {
            p.error.clone().unwrap_or_default()
        }
        Mode::Dialog(Dialog::Fork(f)) => f.error.clone().unwrap_or_default(),
        Mode::Dialog(Dialog::New(f)) => f.error.clone().unwrap_or_default(),
        Mode::Normal => h.flash_now(),
        m => panic!("{open}: {m:?}"),
    };
    assert!(said.contains(why), "{open}: {said:?}");
}

#[test]
fn every_dialog_answered_after_its_machine_was_removed_sends_nothing_and_says_so() {
    for open in OPENERS {
        let mut h = open_on_nugget(open);
        assert!(h.app.remove_host(&nugget()));
        let fx = answer(&mut h);
        // (the picker of a machine that is gone just closes)
        let why = if open == "p" { "" } else { "nugget" };
        assert_nothing_sent_and_said(&h, &fx, open, why);
        assert!(h.app.actions.values().all(|a| a.host != nugget()) || open == "C");
    }
}

#[test]
fn every_dialog_answered_after_its_connection_was_lost_sends_nothing_and_says_so() {
    for open in OPENERS {
        let mut h = open_on_nugget(open);
        h.nug_state(HostState::Lost);
        h.app.flash = None;
        let fx = answer(&mut h);
        let why = if open == "p" { "" } else { "nugget" };
        assert_nothing_sent_and_said(&h, &fx, open, why);
        // a dialog that kept its error closes with Esc; nothing is left over
        h.code(KeyCode::Esc);
        assert_eq!(h.app.mode, Mode::Normal, "{open}");
        assert!(h.app.groups_wanted.is_empty(), "{open}");
    }
}

#[test]
fn late_answers_for_unknown_requests_gone_machines_or_twice_change_nothing() {
    let (here, there) = both();
    let mut h = H::new(here, vec![group("work")]);
    h.nug_connected(work_shown(), &there);
    let before = (h.titles(), h.nug_link().clone(), h.app.mode.clone());
    // a groups save nobody asked for: says it failed, if it failed; keeps
    // what is shown either way
    h.nug_saved(4242, &l(&["zulu"]), Err("nope".into()));
    assert!(h.flash_now().contains("nope"), "{}", h.flash_now());
    assert_eq!(h.nug_link().groups, work_shown());
    // an action outcome nobody asked for, and one twice
    let fx = h.done(4243, Ok(ActionOk::default()));
    assert!(requests(&fx).is_empty() && saves(&fx).is_empty(), "{fx:?}");
    h.select_nug("getaway");
    let fx = h.key('x');
    let r = req_of(&fx);
    h.done(r, Ok(ActionOk::default()));
    assert!(h.app.actions.is_empty());
    let fx = h.done(
        r,
        Ok(ActionOk {
            select: Some("b".into()),
            attach: Some("b".into()),
            ..ActionOk::default()
        }),
    );
    assert!(!attached(&fx), "{fx:?}");
    assert!(h.app.actions.is_empty() && h.app.groups_wanted.is_empty());
    assert_eq!(
        (h.titles(), h.app.mode.clone()),
        (before.0.clone(), before.2)
    );
    // a save answered twice: the second is a stranger
    h.select_nug_host();
    h.key('p');
    h.code(KeyCode::End);
    h.key(' ');
    let req = saves(&h.code(KeyCode::Enter))[0].0;
    let ok = Ok("config.toml".to_string());
    h.nug_saved(req, &l(&[]), ok.clone());
    assert_eq!(h.nug_link().groups, l(&[]));
    assert!(h.app.groups_wanted.is_empty());
    h.nug_saved(req, &l(&["work"]), Err("late".into()));
    assert_eq!(h.nug_link().groups, l(&[]));
    // the machine removed: its save's answer, its events change nothing
    assert!(h.app.remove_host(&nugget()));
    let titles = h.titles();
    let fx = h.app.update(
        Msg::HostGroupsSaved {
            req: 77,
            host: "nugget".into(),
            groups: work_shown(),
            result: ok,
        },
        h.now,
    );
    assert!(sends(&fx).is_empty(), "{fx:?}");
    h.nug_state(HostState::Connected);
    h.nug_ev(HostEventKind::Snapshot(Box::new(Fetched {
        snapshot: snap(&there, &[group("work")], 0),
        groups: work_shown(),
        call: Duration::from_millis(1),
        rtt: Duration::from_millis(1),
        clock: None,
        received_ms: h.now.wall_ms,
    })));
    assert!(h.app.world(&nugget()).is_none());
    assert_eq!(h.titles(), titles);
    assert_eq!(h.app.mode, Mode::Normal);
}

#[test]
fn the_new_dialogs_machine_gone_from_the_choice_steps_to_an_end_of_it() {
    let (here, there) = both();
    let zeta_ev = |h: &mut H, kind: HostEventKind| {
        h.app.update(
            Msg::host_event(HostEvent {
                host: "zeta".into(),
                kind,
            }),
            h.now,
        );
    };
    let setup = |h: &mut H| {
        h.nug_connected(work_shown(), &there);
        assert!(h.app.add_remote("zeta", "zeta", GroupSelection::All, None));
        zeta_ev(h, HostEventKind::State(HostState::Connected));
        zeta_ev(
            h,
            HostEventKind::Snapshot(Box::new(Fetched {
                snapshot: snap(&[], &[], 0),
                groups: GroupSelection::All,
                call: Duration::from_millis(1),
                rtt: Duration::from_millis(1),
                clock: None,
                received_ms: h.now.wall_ms,
            })),
        );
        assert_eq!(
            h.app.new_session_machines(),
            vec![HostId::Local, nugget(), HostId::remote("zeta")]
        );
        h.select_nug("getaway");
        h.key('n');
        h.code(KeyCode::BackTab);
        assert_eq!(h.new_form().focus, NewField::Machine);
        assert_eq!(h.new_form().host, nugget());
    };
    // lost: → the first one offered, ← the last one
    for (k, want) in [
        (KeyCode::Right, HostId::Local),
        (KeyCode::Left, HostId::remote("zeta")),
    ] {
        let mut h = H::new(here.clone(), vec![group("work")]);
        setup(&mut h);
        h.nug_state(HostState::Lost);
        // Enter first: refused, says why
        assert!(requests(&h.code(KeyCode::Enter)).is_empty());
        assert!(
            h.new_form()
                .error
                .as_deref()
                .unwrap_or("")
                .contains("nugget"),
            "{:?}",
            h.new_form().error
        );
        h.code(k);
        let f = h.new_form();
        assert_eq!(f.host, want, "{k:?}");
        assert_eq!(f.error, None, "{k:?}");
    }
    // removed: the same; the request then goes to the machine chosen
    let mut h = H::new(here.clone(), vec![group("work")]);
    setup(&mut h);
    assert!(h.app.remove_host(&nugget()));
    h.code(KeyCode::Left);
    assert_eq!(h.new_form().host, HostId::remote("zeta"));
    // (nothing there yet to propose a path from)
    h.code(KeyCode::Tab);
    h.code(KeyCode::Tab);
    h.typ("/srv");
    let fx = h.code(KeyCode::Enter);
    let r = requests(&fx);
    assert_eq!(r.len(), 1, "{fx:?} {:?}", h.app.mode);
    assert_eq!(r[0].host, HostId::remote("zeta"));
}
