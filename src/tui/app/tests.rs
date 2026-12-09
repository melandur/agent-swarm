//! Reducer tests: pure state transitions, no terminal, no tmux.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use super::*;
use crate::core::model::Session;
use crate::core::tmux::{PaneInfo, TmuxSnapshot};
use crate::tui::keys::Keymap;
use crate::tui::rows::tests::{group, sess};

const WALL0: i64 = 1_800_000_000_000;

fn settings() -> Settings {
    Settings {
        tools: vec!["claude".into(), "shell".into(), "aider".into()],
        default_tool: "shell".into(),
        accounts: vec!["work".into()],
        default_account: None,
        home: Some(PathBuf::from("/home/u")),
        cwd: Some("/home/u/code".into()),
        detach_key: "C-q".into(),
        scope_group: None,
        machine_name: "local".into(),
        no_color: false,
        theme: Theme::Terminal,
        notify: Default::default(),
        sounds: vec!["bell".into(), "complete".into(), "message".into()],
    }
}

fn pane(name: &str, activity: i64) -> PaneInfo {
    PaneInfo {
        session_name: name.into(),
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
        activity,
        attached: 0,
        width: 200,
        height: 50,
        pane_count: 1,
    }
}

/// A snapshot with a live pane for every live session, all with `activity`.
fn snapshot(sessions: &[Session], activity: i64) -> TmuxSnapshot {
    TmuxSnapshot {
        server_running: true,
        taken_at_ms: 0,
        sessions: sessions
            .iter()
            .filter(|s| s.status.is_live())
            .map(|s| (s.tmux_session.clone(), pane(&s.tmux_session, activity)))
            .collect::<HashMap<_, _>>(),
        server_start: None,
        server_pid: None,
    }
}

struct H {
    app: App,
    now: Now,
}

impl H {
    fn new(sessions: Vec<Session>, groups: Vec<Group>) -> H {
        H::sized(sessions, groups, (120, 40))
    }

    fn sized(sessions: Vec<Session>, groups: Vec<Group>, size: (u16, u16)) -> H {
        let now = Now {
            mono: Instant::now(),
            wall_ms: WALL0,
        };
        let mut h = H {
            app: App::new(settings(), size, now),
            now,
        };
        h.status(sessions, groups);
        h
    }

    fn status(&mut self, sessions: Vec<Session>, groups: Vec<Group>) -> Vec<Effect> {
        let snap = snapshot(&sessions, (WALL0 - 60_000) / 1000);
        self.status_with(sessions, groups, Some(snap))
    }

    fn status_with(
        &mut self,
        sessions: Vec<Session>,
        groups: Vec<Group>,
        snap: Option<TmuxSnapshot>,
    ) -> Vec<Effect> {
        let u = StatusUpdate {
            sessions: Some(sessions),
            groups: Some(groups),
            snapshot: snap,
            tmux_error: None,
            error: None,
            elapsed: Duration::from_millis(2),
            deaths: None,
            recover: None,
        };
        self.app.update(Msg::Status(Box::new(u)), self.now)
    }

    fn send(&mut self, k: KeyEvent) -> Vec<Effect> {
        self.app.update(Msg::Key(k), self.now)
    }

    fn code(&mut self, code: KeyCode) -> Vec<Effect> {
        self.send(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn key(&mut self, c: char) -> Vec<Effect> {
        self.code(KeyCode::Char(c))
    }

    fn ctrl(&mut self, c: char) -> Vec<Effect> {
        self.send(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL))
    }

    fn typ(&mut self, s: &str) -> Vec<Effect> {
        let mut fx = Vec::new();
        for c in s.chars() {
            fx.extend(self.key(c));
        }
        fx
    }

    fn advance(&mut self, ms: u64) -> Vec<Effect> {
        self.now.mono += Duration::from_millis(ms);
        self.now.wall_ms += i64::try_from(ms).unwrap();
        self.app.update(Msg::Tick, self.now)
    }

    fn done(&mut self, req: u64, result: Result<ActionOk, ActionFailed>) -> Vec<Effect> {
        self.app
            .update(Msg::ActionDone(ActionOutcome { req, result }), self.now)
    }

    fn selected(&self) -> String {
        match self.app.selected_row() {
            Some(r @ Row::Session { .. }) => self.app.row_session(r).unwrap().title.clone(),
            Some(Row::Group { name, .. }) => {
                format!("[{}]", name.clone().unwrap_or_else(|| "~".into()))
            }
            Some(Row::Host { host, .. }) => format!("@{host}"),
            None => "<none>".into(),
        }
    }

    /// Move down until the session titled `title` is selected.
    fn select_title(&mut self, title: &str) {
        for _ in 0..self.app.rows.len() {
            self.key('k');
        }
        for _ in 0..self.app.rows.len() {
            if self.selected() == title {
                return;
            }
            self.key('j');
        }
        panic!("cannot select {title}: {:?}", self.titles());
    }

    fn titles(&self) -> Vec<String> {
        self.app
            .rows
            .iter()
            .map(|r| match r {
                Row::Session { depth, .. } => {
                    let title = &self.app.row_session(r).unwrap().title;
                    format!("{}{title}", "-".repeat(*depth))
                }
                Row::Group {
                    name, collapsed, ..
                } => format!(
                    "{}{}",
                    if *collapsed { "+" } else { "#" },
                    name.clone().unwrap_or_else(|| "~".into())
                ),
                Row::Host {
                    host, collapsed, ..
                } => format!("@{host}{}", if *collapsed { "+" } else { "" }),
            })
            .collect()
    }
}

fn runs(fx: &[Effect]) -> Vec<&Action> {
    fx.iter()
        .filter_map(|e| match e {
            Effect::Run(r) => Some(&r.action),
            _ => None,
        })
        .collect()
}

fn req_of(fx: &[Effect]) -> u64 {
    fx.iter()
        .find_map(|e| match e {
            Effect::Run(r) => Some(r.req),
            _ => None,
        })
        .expect("a Run effect")
}

fn captures(fx: &[Effect]) -> Vec<&CaptureRequest> {
    fx.iter()
        .filter_map(|e| match e {
            Effect::Capture(c) => Some(c),
            _ => None,
        })
        .collect()
}

fn three() -> Vec<Session> {
    vec![
        sess("a", "alpha", None, Status::Idle),
        sess("b", "beta", None, Status::Running),
        sess("c", "gamma", None, Status::Stopped),
    ]
}

// ----- navigation --------------------------------------------------------------

#[test]
fn first_load_selects_first_session_and_navigation_is_bounded() {
    let mut h = H::new(three(), vec![]);
    assert!(h.app.loaded);
    assert_eq!(h.selected(), "alpha");
    h.key('k');
    assert_eq!(h.selected(), "alpha");
    h.key('j');
    assert_eq!(h.selected(), "beta");
    h.code(KeyCode::Down);
    assert_eq!(h.selected(), "gamma");
    h.key('j');
    assert_eq!(h.selected(), "gamma");
    h.key('g');
    assert_eq!(h.selected(), "alpha");
    h.key('G');
    assert_eq!(h.selected(), "gamma");
    h.code(KeyCode::Home);
    h.code(KeyCode::PageDown);
    assert_eq!(h.selected(), "gamma");
    h.code(KeyCode::Up);
    assert_eq!(h.selected(), "beta");
    h.ctrl('u');
    assert_eq!(h.selected(), "alpha");
}

#[test]
fn quit_keys_and_release_events() {
    let mut h = H::new(three(), vec![]);
    assert_eq!(h.key('q'), vec![Effect::Quit]);
    assert_eq!(h.ctrl('c'), vec![Effect::Quit]);
    // Ctrl-C quits even from a dialog or the filter
    h.key('/');
    assert_eq!(h.ctrl('c'), vec![Effect::Quit]);
    let mut release = KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE);
    release.kind = KeyEventKind::Release;
    h.code(KeyCode::Esc);
    h.send(release);
    assert_eq!(h.selected(), "alpha");
}

#[test]
fn scrolling_keeps_selection_visible() {
    let sessions: Vec<Session> = (0..100)
        .map(|i| sess(&format!("s{i:03}"), &format!("t{i:03}"), None, Status::Idle))
        .collect();
    let mut h = H::sized(sessions, vec![], (80, 12));
    let h_list = usize::from(h.app.areas().list_inner.height);
    assert!(h_list > 0);
    for _ in 0..50 {
        h.key('j');
        assert!(h.app.selected >= h.app.scroll);
        assert!(h.app.selected < h.app.scroll + h_list);
    }
    h.key('G');
    assert_eq!(h.app.selected, 99);
    assert_eq!(h.app.scroll, 100 - h_list);
    // shrinking the terminal keeps the selection visible
    h.app.update(Msg::Resize(80, 6), h.now);
    let h2 = usize::from(h.app.areas().list_inner.height).max(1);
    assert!(h.app.selected < h.app.scroll + h2);
}

// ----- groups ------------------------------------------------------------------

#[test]
fn collapse_and_expand_groups_and_persist() {
    let sessions = vec![
        sess("a", "alpha", Some("work"), Status::Idle),
        sess("b", "beta", Some("work"), Status::Idle),
        sess("c", "gamma", Some("play"), Status::Idle),
    ];
    let mut h = H::new(sessions, vec![group("work"), group("play")]);
    assert_eq!(h.titles(), vec!["#work", "alpha", "beta", "#play", "gamma"]);
    assert_eq!(h.selected(), "alpha");
    h.key('j'); // beta
    let fx = h.key('h');
    assert_eq!(h.titles(), vec!["+work", "#play", "gamma"]);
    assert_eq!(h.selected(), "[work]");
    assert_eq!(
        runs(&fx),
        vec![&Action::SetCollapsed {
            group: "work".into(),
            collapsed: true
        }]
    );
    // the quiet action does not flash or refresh
    let fx = h.done(req_of(&fx), Ok(ActionOk::default()));
    assert!(fx.is_empty());
    assert!(h.app.flash.is_none());
    // h on a collapsed header does nothing
    assert!(runs(&h.key('h')).is_empty());
    let fx = h.key('l');
    assert_eq!(h.titles(), vec!["#work", "alpha", "beta", "#play", "gamma"]);
    assert_eq!(runs(&fx).len(), 1);
    // Space and Enter toggle on headers
    h.key(' ');
    assert_eq!(h.titles()[0], "+work");
    h.code(KeyCode::Enter);
    assert_eq!(h.titles()[0], "#work");
    // collapsed state survives status updates and is seeded from the db
    h.key('h');
    let mut g = group("play");
    g.collapsed = true;
    h.status(
        vec![
            sess("a", "alpha", Some("work"), Status::Idle),
            sess("b", "beta", Some("work"), Status::Idle),
            sess("c", "gamma", Some("play"), Status::Idle),
        ],
        vec![group("work"), g],
    );
    // "play" was already known (not collapsed): local state wins
    assert_eq!(h.titles(), vec!["+work", "#play", "gamma"]);
}

#[test]
fn groups_collapsed_in_db_start_collapsed() {
    let mut g = group("work");
    g.collapsed = true;
    let h = H::new(
        vec![sess("a", "alpha", Some("work"), Status::Idle)],
        vec![g],
    );
    assert_eq!(h.titles(), vec!["+work"]);
}

#[test]
fn ungrouped_only_list_cannot_collapse() {
    let mut h = H::new(three(), vec![]);
    let fx = h.key('h');
    assert!(runs(&fx).is_empty());
    assert_eq!(h.titles(), vec!["alpha", "beta", "gamma"]);
}

// ----- filter ------------------------------------------------------------------

#[test]
fn incremental_filter_enter_keeps_esc_clears() {
    let mut h = H::new(three(), vec![]);
    h.key('j'); // beta
    h.key('/');
    assert!(matches!(h.app.mode, Mode::Filter(_)));
    h.typ("gam");
    assert_eq!(h.titles(), vec!["gamma"]);
    assert_eq!(h.selected(), "gamma");
    h.code(KeyCode::Backspace);
    h.code(KeyCode::Backspace);
    assert_eq!(h.app.filter, "g");
    h.key('a');
    h.code(KeyCode::Enter);
    assert_eq!(h.app.mode, Mode::Normal);
    assert_eq!(h.app.filter, "ga");
    assert_eq!(h.titles(), vec!["gamma"]);
    // j/k now navigate (not typed into the filter)
    h.key('k');
    assert_eq!(h.app.filter, "ga");
    // Esc in normal mode clears the filter
    h.code(KeyCode::Esc);
    assert_eq!(h.app.filter, "");
    assert_eq!(h.titles().len(), 3);
    assert_eq!(h.selected(), "gamma");
    // Esc while editing clears and leaves
    h.key('/');
    h.typ("zzz");
    assert!(h.app.rows.is_empty());
    h.code(KeyCode::Esc);
    assert_eq!(h.app.mode, Mode::Normal);
    assert_eq!(h.titles().len(), 3);
    // paste goes into the filter
    h.key('/');
    h.app.update(Msg::Paste("alp\nha".into()), h.now);
    assert_eq!(h.app.filter, "alpha");
    assert_eq!(h.titles(), vec!["alpha"]);
}

#[test]
fn status_filter_cycles() {
    let mut h = H::new(three(), vec![]);
    h.code(KeyCode::Tab);
    assert_eq!(h.app.status_filter, Some(Status::Waiting));
    assert!(h.app.rows.is_empty());
    h.code(KeyCode::Tab);
    assert_eq!(h.app.status_filter, Some(Status::Running));
    assert_eq!(h.titles(), vec!["beta"]);
    h.code(KeyCode::BackTab);
    h.code(KeyCode::BackTab);
    assert_eq!(h.app.status_filter, None);
    assert_eq!(h.titles().len(), 3);
    h.code(KeyCode::BackTab);
    assert_eq!(h.app.status_filter, Some(Status::Stopped));
    h.code(KeyCode::Esc);
    assert_eq!(h.app.status_filter, None);
}

// ----- selection stability -----------------------------------------------------

#[test]
fn selection_follows_the_session_when_the_list_changes() {
    let mut h = H::new(three(), vec![]);
    h.key('j');
    assert_eq!(h.selected(), "beta");
    // a session appears above the cursor
    let mut s = vec![sess("0", "zero", None, Status::Idle)];
    s.extend(three());
    h.status(s, vec![]);
    assert_eq!(h.titles(), vec!["zero", "alpha", "beta", "gamma"]);
    assert_eq!(h.selected(), "beta");
    assert_eq!(h.app.selected, 2);
    // the selected session is deleted elsewhere: the next one takes its place
    h.status(
        vec![
            sess("0", "zero", None, Status::Idle),
            sess("a", "alpha", None, Status::Idle),
            sess("c", "gamma", None, Status::Stopped),
        ],
        vec![],
    );
    assert_eq!(h.selected(), "gamma");
    // ... and when the last row goes, the selection clamps
    h.status(vec![sess("0", "zero", None, Status::Idle)], vec![]);
    assert_eq!(h.selected(), "zero");
    h.status(vec![], vec![]);
    assert_eq!(h.selected(), "<none>");
    assert!(h.app.selected_session().is_none());
    // status changes do not move the cursor
    let mut h = H::new(three(), vec![]);
    h.key('j');
    let mut s = three();
    s[1].status = Status::Waiting;
    s[0].status = Status::Stopped;
    h.status(s, vec![]);
    assert_eq!(h.selected(), "beta");
}

#[test]
fn moving_a_session_to_another_group_keeps_it_selected() {
    let mut h = H::new(
        vec![
            sess("a", "alpha", Some("g1"), Status::Idle),
            sess("b", "beta", Some("g1"), Status::Idle),
        ],
        vec![group("g1"), group("g2")],
    );
    assert_eq!(h.selected(), "alpha");
    h.status(
        vec![
            sess("a", "alpha", Some("g2"), Status::Idle),
            sess("b", "beta", Some("g1"), Status::Idle),
        ],
        vec![group("g1"), group("g2")],
    );
    assert_eq!(h.titles(), vec!["#g1", "beta", "#g2", "alpha"]);
    assert_eq!(h.selected(), "alpha");
}

#[test]
fn children_are_listed_under_their_parent() {
    let mut s = three();
    s.push(sess("d", "delta", None, Status::Idle));
    s[3].parent_id = Some("a".into());
    let h = H::new(s, vec![]);
    assert_eq!(h.titles(), vec!["alpha", "-delta", "beta", "gamma"]);
}

// ----- actions -----------------------------------------------------------------

#[test]
fn session_actions_run_off_thread_and_report() {
    let mut h = H::new(three(), vec![]);
    let fx = h.key('x');
    assert_eq!(runs(&fx), vec![&Action::Stop("a".into())]);
    assert_eq!(h.app.pending.get("a").map(String::as_str), Some("stopping"));
    let fx = h.done(
        req_of(&fx),
        Ok(ActionOk {
            message: Some("stopped alpha".into()),
            ..ActionOk::default()
        }),
    );
    assert!(fx.contains(&Effect::RefreshStatus));
    assert!(h.app.pending.is_empty());
    let fl = h.app.flash.clone().unwrap();
    assert_eq!(fl.text, "stopped alpha");
    assert_eq!(fl.level, Level::Ok);

    for (k, action) in [
        ('s', Action::Start("a".into())),
        ('r', Action::Restart("a".into())),
        ('a', Action::Ack("a".into())),
    ] {
        let fx = h.key(k);
        assert_eq!(runs(&fx), vec![&action]);
        h.done(req_of(&fx), Ok(ActionOk::default()));
    }
    // errors become a transient error line that expires
    let fx = h.key('s');
    h.done(
        req_of(&fx),
        Err("session 'alpha' is already running".into()),
    );
    let fl = h.app.flash.clone().unwrap();
    assert_eq!(fl.level, Level::Error);
    assert!(fl.text.contains("start alpha failed"), "{}", fl.text);
    assert!(h.app.next_deadline().is_some());
    h.advance(11_000);
    assert!(h.app.flash.is_none());
}

#[test]
fn actions_on_a_group_header_need_a_session() {
    let mut h = H::new(
        vec![sess("a", "alpha", Some("g"), Status::Idle)],
        vec![group("g")],
    );
    h.key('k');
    assert_eq!(h.selected(), "[g]");
    for k in ['s', 'x', 'r', 'a', 'm'] {
        assert!(runs(&h.key(k)).is_empty(), "{k}");
        assert_eq!(h.app.mode, Mode::Normal, "{k}");
    }
    assert!(h.app.flash.is_some());
}

#[test]
fn delete_asks_first_and_defaults_to_yes() {
    let mut h = H::new(three(), vec![]);
    h.key('d');
    let Mode::Dialog(Dialog::Confirm(c)) = &h.app.mode else {
        panic!("expected a confirm dialog, got {:?}", h.app.mode);
    };
    assert_eq!(c.kind, ConfirmKind::Delete(SessionKey::local("a")));
    assert!(c.default_yes);
    assert!(c.message.contains("alpha"));
    assert!(c.message.contains("idle"), "{}", c.message);
    // n, N, q and Esc cancel
    for k in [
        KeyCode::Char('n'),
        KeyCode::Char('N'),
        KeyCode::Char('q'),
        KeyCode::Esc,
    ] {
        assert!(runs(&h.code(k)).is_empty(), "{k:?}");
        assert_eq!(h.app.mode, Mode::Normal, "{k:?}");
        h.key('d');
    }
    // other keys keep the dialog open
    for k in ['z', 'd', ' '] {
        assert!(runs(&h.key(k)).is_empty(), "{k:?}");
        assert!(matches!(h.app.mode, Mode::Dialog(_)), "{k:?}");
    }
    // Enter = yes
    let fx = h.code(KeyCode::Enter);
    assert_eq!(runs(&fx), vec![&Action::Delete("a".into())]);
    assert_eq!(h.app.mode, Mode::Normal);
    assert_eq!(h.app.pending.get("a").map(String::as_str), Some("deleting"));
    // and so do y and Y
    for k in ['y', 'Y'] {
        let mut h = H::new(three(), vec![]);
        h.key('d');
        let fx = h.key(k);
        assert_eq!(runs(&fx), vec![&Action::Delete("a".into())], "{k}");
        assert_eq!(h.app.mode, Mode::Normal, "{k}");
    }
}

#[test]
fn delete_on_a_group_header_deletes_the_group() {
    let on_empty = || {
        let mut h = H::new(
            vec![sess("a", "alpha", Some("g"), Status::Idle)],
            vec![group("g"), group("empty")],
        );
        h.key('G');
        assert_eq!(h.selected(), "[empty]");
        h.key('d');
        h
    };
    let mut h = on_empty();
    let Mode::Dialog(Dialog::Confirm(c)) = &h.app.mode else {
        panic!("expected a confirm dialog, got {:?}", h.app.mode);
    };
    assert_eq!(
        c.kind,
        ConfirmKind::DeleteGroup(HostId::Local, "empty".into())
    );
    assert!(c.default_yes);
    // Esc keeps it
    assert!(runs(&h.code(KeyCode::Esc)).is_empty());
    assert_eq!(h.app.mode, Mode::Normal);
    // Enter deletes
    h.key('d');
    let fx = h.code(KeyCode::Enter);
    assert_eq!(runs(&fx), vec![&Action::DeleteGroup("empty".into())]);
    // so does y
    let mut h = on_empty();
    let fx = h.key('y');
    assert_eq!(runs(&fx), vec![&Action::DeleteGroup("empty".into())]);
}

#[test]
fn rename_on_a_group_header_renames_the_group() {
    let sessions = || {
        vec![
            sess("a", "alpha", Some("work"), Status::Idle),
            sess("b", "beta", Some("play"), Status::Idle),
        ]
    };
    let mut h = H::new(sessions(), vec![group("work"), group("play")]);
    h.key('k');
    assert_eq!(h.selected(), "[work]");
    assert!(h.app.offers(Cmd::Rename));
    h.key('h'); // collapsed: the state follows the rename
    assert_eq!(h.titles(), vec!["+work", "#play", "beta"]);
    assert!(runs(&h.key('R')).is_empty());
    let Mode::Dialog(Dialog::RenameGroup(p)) = &h.app.mode else {
        panic!("expected the rename-group dialog, got {:?}", h.app.mode);
    };
    assert_eq!(p.input.value(), "work");
    // unchanged: Enter just closes
    assert!(runs(&h.code(KeyCode::Enter)).is_empty());
    assert_eq!(h.app.mode, Mode::Normal);
    // empty: an error, the dialog stays
    h.key('R');
    h.ctrl('u');
    assert!(runs(&h.code(KeyCode::Enter)).is_empty());
    let Mode::Dialog(Dialog::RenameGroup(p)) = &h.app.mode else {
        panic!("expected the dialog to stay open");
    };
    assert!(p.error.as_deref().is_some_and(|e| e.contains("empty")));
    h.typ("  job ");
    let fx = h.code(KeyCode::Enter);
    assert_eq!(
        runs(&fx),
        vec![&Action::RenameGroup {
            from: Some("work".into()),
            to: "job".into()
        }]
    );
    // a refusal stays in the dialog
    let e = "cannot rename group 'work' to 'job': a group named 'job' already exists".to_string();
    h.done(req_of(&fx), Err(e.clone().into()));
    let Mode::Dialog(Dialog::RenameGroup(p)) = &h.app.mode else {
        panic!("expected the dialog to stay open");
    };
    assert_eq!(p.error.as_ref(), Some(&e));
    let fx = h.code(KeyCode::Enter);
    h.done(req_of(&fx), Ok(ActionOk::default()));
    assert_eq!(h.app.mode, Mode::Normal);
    // shown at once, still collapsed and selected
    assert_eq!(h.titles(), vec!["+job", "#play", "beta"]);
    assert_eq!(h.selected(), "[job]");
    // and the next pass agrees
    let mut moved = sessions();
    moved[0].group = Some("job".into());
    h.status(moved, vec![group("job"), group("play")]);
    assert_eq!(h.titles(), vec!["+job", "#play", "beta"]);
    assert_eq!(h.selected(), "[job]");
}

#[test]
fn rename_on_the_ungrouped_header_puts_them_into_a_new_group() {
    let sessions = || {
        vec![
            sess("a", "alpha", Some("g"), Status::Idle),
            sess("b", "beta", None, Status::Idle),
            sess("c", "gamma", None, Status::Idle),
        ]
    };
    let mut h = H::new(sessions(), vec![group("g")]);
    // ungrouped sessions come first, under their own header
    h.key('g');
    h.key('k');
    assert_eq!(h.selected(), "[~]");
    assert!(h.app.offers(Cmd::Rename));
    assert!(runs(&h.key('R')).is_empty());
    let Mode::Dialog(Dialog::RenameGroup(p)) = &h.app.mode else {
        panic!("expected the rename-group dialog, got {:?}", h.app.mode);
    };
    assert_eq!(p.input.value(), "", "no name yet");
    assert_eq!(p.session_title, "ungrouped");
    // Enter without a name: an error, the dialog stays
    assert!(runs(&h.code(KeyCode::Enter)).is_empty());
    assert!(matches!(h.app.mode, Mode::Dialog(Dialog::RenameGroup(_))));
    h.typ("misc");
    let fx = h.code(KeyCode::Enter);
    assert_eq!(
        runs(&fx),
        vec![&Action::RenameGroup {
            from: None,
            to: "misc".into()
        }]
    );
    h.done(req_of(&fx), Ok(ActionOk::default()));
    assert_eq!(h.app.mode, Mode::Normal);
    // shown at once: no ungrouped header, the new group last and selected
    assert_eq!(h.titles(), vec!["#g", "alpha", "#misc", "beta", "gamma"]);
    assert_eq!(h.selected(), "[misc]");
    // and the next pass agrees
    let mut moved = sessions();
    moved[1].group = Some("misc".into());
    moved[2].group = Some("misc".into());
    h.status(moved, vec![group("g"), group("misc")]);
    assert_eq!(h.titles(), vec!["#g", "alpha", "#misc", "beta", "gamma"]);
    assert_eq!(h.selected(), "[misc]");
}

#[test]
fn renaming_the_scoped_group_keeps_the_scope() {
    let now = Now {
        mono: Instant::now(),
        wall_ms: WALL0,
    };
    let mut s = settings();
    s.scope_group = Some("work".into());
    let mut h = H {
        app: App::new(s, (120, 40), now),
        now,
    };
    h.status(
        vec![sess("a", "alpha", Some("work"), Status::Idle)],
        vec![group("work")],
    );
    h.key('k');
    h.key('R');
    h.ctrl('u');
    h.typ("job");
    let fx = h.code(KeyCode::Enter);
    h.done(req_of(&fx), Ok(ActionOk::default()));
    assert_eq!(h.app.settings.scope_group.as_deref(), Some("job"));
    h.status(
        vec![sess("a", "alpha", Some("job"), Status::Idle)],
        vec![group("job")],
    );
    assert_eq!(h.titles(), vec!["#job", "alpha"]);
}

#[test]
fn enter_attaches_live_sessions_and_offers_to_start_stopped_ones() {
    let mut h = H::new(three(), vec![]);
    assert_eq!(
        h.code(KeyCode::Enter),
        vec![Effect::Attach(SessionKey::local("a"))]
    );
    h.key('G'); // gamma, stopped
    assert!(h.code(KeyCode::Enter).is_empty());
    let Mode::Dialog(Dialog::Confirm(c)) = &h.app.mode else {
        panic!("expected confirm");
    };
    assert_eq!(c.kind, ConfirmKind::StartAttach(SessionKey::local("c")));
    assert!(c.default_yes);
    // Esc and n cancel
    for k in [KeyCode::Esc, KeyCode::Char('n')] {
        assert!(runs(&h.code(k)).is_empty(), "{k:?}");
        assert_eq!(h.app.mode, Mode::Normal, "{k:?}");
        assert!(h.code(KeyCode::Enter).is_empty());
    }
    // Enter starts and attaches
    let fx = h.code(KeyCode::Enter);
    assert_eq!(runs(&fx), vec![&Action::StartThenAttach("c".into())]);
    let fx = h.done(
        req_of(&fx),
        Ok(ActionOk {
            attach: Some("c".into()),
            ..ActionOk::default()
        }),
    );
    assert!(fx.contains(&Effect::Attach(SessionKey::local("c"))));
    // coming back: a refresh, and a failed attach is reported
    let fx = h.app.update(
        Msg::AttachDone {
            id: "c".into(),
            result: Err("session 'gamma' is not running".into()),
        },
        h.now,
    );
    assert!(fx.contains(&Effect::RefreshStatus));
    assert!(h.app.flash.as_ref().unwrap().text.contains("not running"));
}

/// What a pane looks like in the status pass's snapshot.
#[derive(Clone, Copy, Debug)]
enum PaneState {
    Live,
    /// Its process exited; tmux keeps the pane (`remain-on-exit`).
    Dead,
    None,
}

/// One session "e" (status `status`) with its pane in state `pane`,
/// selected.
fn one_with_pane(status: Status, pane_state: PaneState) -> H {
    let s = sess("e", "echo", None, status);
    let mut snap = snapshot(&[], 0);
    match pane_state {
        PaneState::Live => {
            snap.sessions
                .insert(s.tmux_session.clone(), pane(&s.tmux_session, 0));
        }
        PaneState::Dead => {
            let mut p = pane(&s.tmux_session, 0);
            p.dead = true;
            p.dead_status = Some(1);
            snap.sessions.insert(s.tmux_session.clone(), p);
        }
        PaneState::None => {}
    }
    let mut h = H::new(vec![], vec![]);
    h.status_with(vec![s], vec![], Some(snap));
    assert_eq!(h.selected(), "echo");
    h
}

/// Enter decides by the pane, as the core does (attach needs a live pane,
/// start refuses one and reaps a dead one), never by the status word; the
/// footer's `offers` and label follow the same answer.
#[test]
fn enter_goes_by_the_pane_not_the_status_word() {
    use PaneState::{Dead, Live, None as NoPane};
    // an error reported while the process still runs: attach directly, to
    // see what went wrong (no dialog: starting it would be refused)
    let mut h = one_with_pane(Status::Error, Live);
    assert_eq!(
        h.app.enter_action(&HostId::Local, &h.app.sessions[0]),
        EnterAction::Attach
    );
    assert!(h.app.offers(Cmd::Attach));
    assert!(!h.app.offers(Cmd::Start));
    assert!(h.app.offers(Cmd::Stop) && h.app.offers(Cmd::Restart));
    assert_eq!(
        h.code(KeyCode::Enter),
        vec![Effect::Attach(SessionKey::local("e"))]
    );
    assert_eq!(h.app.mode, Mode::Normal);
    // while an action is in flight too, like any live session
    h.app.pending.insert("e".into(), "stopping".into());
    assert_eq!(
        h.code(KeyCode::Enter),
        vec![Effect::Attach(SessionKey::local("e"))]
    );

    // the process exited and its pane was kept: nothing to attach to, so
    // start (which reaps the dead pane) and attach, after asking
    for pane_state in [Dead, NoPane] {
        let mut h = one_with_pane(Status::Error, pane_state);
        assert_eq!(
            h.app.enter_action(&HostId::Local, &h.app.sessions[0]),
            EnterAction::StartAttach,
            "{pane_state:?}"
        );
        assert!(h.app.offers(Cmd::Attach) && h.app.offers(Cmd::Start));
        assert!(!h.app.offers(Cmd::Stop) && !h.app.offers(Cmd::Restart));
        assert!(h.code(KeyCode::Enter).is_empty(), "{pane_state:?}");
        let Mode::Dialog(Dialog::Confirm(c)) = &h.app.mode else {
            panic!(
                "{pane_state:?}: expected the start dialog, got {:?}",
                h.app.mode
            );
        };
        assert_eq!(c.kind, ConfirmKind::StartAttach(SessionKey::local("e")));
        assert_eq!(c.message, "'echo' is error. Start it and attach?");
        let fx = h.key('y');
        assert_eq!(runs(&fx), vec![&Action::StartThenAttach("e".into())]);
    }

    // the other statuses as before: live ones (with their pane) attach,
    // a stopped one asks to start
    for st in [
        Status::Starting,
        Status::Running,
        Status::Waiting,
        Status::Idle,
    ] {
        let mut h = one_with_pane(st, Live);
        assert_eq!(
            h.code(KeyCode::Enter),
            vec![Effect::Attach(SessionKey::local("e"))],
            "{st}"
        );
        assert_eq!(h.app.mode, Mode::Normal, "{st}");
        assert!(h.app.offers(Cmd::Attach), "{st}");
    }
    for pane_state in [Dead, NoPane] {
        let mut h = one_with_pane(Status::Stopped, pane_state);
        assert!(h.code(KeyCode::Enter).is_empty());
        assert!(
            matches!(
                &h.app.mode,
                Mode::Dialog(Dialog::Confirm(Confirm {
                    kind: ConfirmKind::StartAttach(_),
                    ..
                }))
            ),
            "{pane_state:?}: {:?}",
            h.app.mode
        );
    }
    // a stopped row whose pane is live (a SessionEnd while the process
    // is still exiting, a session not adopted yet): attach, like an error
    let mut h = one_with_pane(Status::Stopped, Live);
    assert_eq!(
        h.code(KeyCode::Enter),
        vec![Effect::Attach(SessionKey::local("e"))]
    );
}

/// Where neither attach nor start would work, Enter says why and does
/// nothing (and the footer does not offer it).
#[test]
fn enter_refuses_what_the_core_would_refuse() {
    // a live status but no pane yet (a start in progress elsewhere):
    // attach needs a pane, start refuses an open launch
    let mut h = one_with_pane(Status::Starting, PaneState::None);
    assert!(matches!(
        h.app.enter_action(&HostId::Local, &h.app.sessions[0]),
        EnterAction::Refused(_)
    ));
    assert!(!h.app.offers(Cmd::Attach) && !h.app.offers(Cmd::Start));
    assert!(h.code(KeyCode::Enter).is_empty());
    assert_eq!(h.app.mode, Mode::Normal);
    let text = &h.app.flash.as_ref().unwrap().text;
    assert_eq!(
        text,
        "echo is starting but has no live pane yet: nothing to attach to"
    );

    // archived: the core refuses to start it (attaching a live one is fine)
    let mut s = sess("e", "echo", None, Status::Stopped);
    s.archived_at = Some(WALL0 - 1_000);
    let mut h = H::new(vec![s], vec![]);
    h.key('A');
    assert_eq!(h.selected(), "echo");
    assert!(!h.app.offers(Cmd::Attach));
    assert!(h.code(KeyCode::Enter).is_empty());
    assert_eq!(h.app.mode, Mode::Normal);
    let text = &h.app.flash.as_ref().unwrap().text;
    assert!(
        text.contains("archived") && text.contains("unarchive"),
        "{text}"
    );

    // busy: the guard says so (unchanged)
    let mut h = one_with_pane(Status::Error, PaneState::Dead);
    h.app.pending.insert("e".into(), "starting".into());
    assert!(!h.app.offers(Cmd::Attach));
    assert!(h.code(KeyCode::Enter).is_empty());
    assert_eq!(h.app.mode, Mode::Normal);
    assert_eq!(
        h.app.flash.as_ref().unwrap().text,
        "echo is busy (starting…)"
    );
}

/// The delete dialog warns that a live pane is killed, whatever the
/// status says.
#[test]
fn delete_warns_about_a_live_pane_of_an_error_session() {
    let mut h = one_with_pane(Status::Error, PaneState::Live);
    h.key('d');
    let Mode::Dialog(Dialog::Confirm(c)) = &h.app.mode else {
        panic!("expected a confirm dialog, got {:?}", h.app.mode);
    };
    assert!(
        c.message.contains("tmux session is killed"),
        "{}",
        c.message
    );
    let mut h = one_with_pane(Status::Error, PaneState::Dead);
    h.key('d');
    let Mode::Dialog(Dialog::Confirm(c)) = &h.app.mode else {
        panic!("expected a confirm dialog, got {:?}", h.app.mode);
    };
    assert_eq!(c.message, "Delete 'echo'? Its data is removed.");
}

// ----- dialogs -----------------------------------------------------------------

#[test]
fn new_session_dialog_builds_the_request() {
    let mut h = H::new(
        vec![sess("a", "alpha", Some("work"), Status::Idle)],
        vec![group("work")],
    );
    h.key('n');
    let Mode::Dialog(Dialog::New(f)) = &h.app.mode else {
        panic!("expected the new dialog");
    };
    // defaults: the selected session's path and group, the default tool
    assert_eq!(f.path.value(), "/work/alpha");
    assert_eq!(f.group.value(), "work");
    assert_eq!(f.tool, 1);
    assert!(f.start);
    // the name comes first and has the focus: typing names the session
    assert_eq!(f.focus, NewField::Title);
    assert_eq!(f.title.value(), "");
    h.typ("my title");
    let Mode::Dialog(Dialog::New(f)) = &h.app.mode else {
        panic!()
    };
    assert_eq!(f.title.value(), "my title");
    // empty path is rejected inside the dialog
    h.code(KeyCode::Tab); // path
    h.ctrl('u');
    assert!(runs(&h.code(KeyCode::Enter)).is_empty());
    let Mode::Dialog(Dialog::New(f)) = &h.app.mode else {
        panic!()
    };
    assert!(f.error.as_deref().unwrap().contains("path"));
    h.typ("~/code/x");
    h.code(KeyCode::Tab); // group
    h.ctrl('u');
    h.code(KeyCode::Tab); // tool
    h.code(KeyCode::Left); // shell -> claude
    h.code(KeyCode::Down); // account
    h.code(KeyCode::Right); // default -> work
    h.code(KeyCode::Tab); // start
    h.key(' '); // no
    let fx = h.code(KeyCode::Enter);
    assert_eq!(
        runs(&fx),
        vec![&Action::Add(AddRequest {
            path: "~/code/x".into(),
            title: Some("my title".into()),
            group: None,
            tool: "claude".into(),
            account: Some("work".into()),
            start: false,
            parent: None,
        })]
    );
    let req = req_of(&fx);
    // keys are ignored while busy
    h.key('x');
    let Mode::Dialog(Dialog::New(f)) = &h.app.mode else {
        panic!()
    };
    assert_eq!(f.busy, Some(req));
    // a failure keeps the dialog open with the error
    h.done(req, Err("path /x: No such file".into()));
    let Mode::Dialog(Dialog::New(f)) = &h.app.mode else {
        panic!()
    };
    assert_eq!(f.error.as_deref(), Some("path /x: No such file"));
    assert!(f.busy.is_none());
    assert!(h.app.flash.is_none(), "error shown in the dialog only");
    // success closes it and selects the new session when it appears
    let fx = h.code(KeyCode::Enter);
    h.done(
        req_of(&fx),
        Ok(ActionOk {
            message: Some("created my title".into()),
            select: Some("new".into()),
            ..ActionOk::default()
        }),
    );
    assert_eq!(h.app.mode, Mode::Normal);
    h.status(
        vec![
            sess("a", "alpha", Some("work"), Status::Idle),
            sess("new", "my title", None, Status::Stopped),
        ],
        vec![group("work")],
    );
    assert_eq!(h.selected(), "my title");
}

/// Tab and the arrows move through the fields in the order they are
/// shown (the name first), around at the ends; an empty name is left to
/// the directory name (no title in the request).
#[test]
fn new_session_dialog_tabs_in_display_order_and_an_empty_name_defaults() {
    let mut h = H::new(
        vec![sess("a", "alpha", Some("work"), Status::Idle)],
        vec![group("work")],
    );
    h.key('n');
    let focus = |h: &H| match &h.app.mode {
        Mode::Dialog(Dialog::New(f)) => f.focus,
        m => panic!("{m:?}"),
    };
    let mut seen = vec![focus(&h)];
    for _ in 0..NewField::ALL.len() {
        h.code(KeyCode::Tab);
        seen.push(focus(&h));
    }
    let mut want = NewField::ALL.to_vec();
    want.push(NewField::ALL[0]);
    assert_eq!(seen, want);
    h.code(KeyCode::BackTab);
    assert_eq!(focus(&h), *NewField::ALL.last().unwrap());
    h.code(KeyCode::Down);
    assert_eq!(focus(&h), NewField::Title);
    h.code(KeyCode::Up);
    assert_eq!(focus(&h), NewField::Start);
    // pasting goes to the focused field: the name
    h.code(KeyCode::Down);
    h.app.update(Msg::Paste("pasted".into()), h.now);
    let Mode::Dialog(Dialog::New(f)) = &h.app.mode else {
        panic!()
    };
    assert_eq!(f.title.value(), "pasted");
    // a new child gets the same order and focus
    h.code(KeyCode::Esc);
    h.key('c');
    let Mode::Dialog(Dialog::New(f)) = &h.app.mode else {
        panic!()
    };
    assert!(f.parent.is_some());
    assert_eq!(f.focus, NewField::Title);
    // left empty, the name is the core's to choose (the directory name)
    let fx = h.code(KeyCode::Enter);
    match runs(&fx).as_slice() {
        [Action::Add(r)] => {
            assert_eq!(r.title, None);
            assert_eq!(r.path, "/work/alpha");
            assert_eq!(r.parent.as_deref(), Some("a"));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn new_session_dialog_without_selection_uses_cwd_with_tilde() {
    let mut h = H::new(vec![], vec![]);
    h.key('n');
    let Mode::Dialog(Dialog::New(f)) = &h.app.mode else {
        panic!()
    };
    assert_eq!(f.path.value(), "~/code");
    assert_eq!(f.group.value(), "");
    h.code(KeyCode::Esc);
    assert_eq!(h.app.mode, Mode::Normal);
}

#[test]
fn rename_dialog() {
    let mut h = H::new(three(), vec![]);
    h.key('R');
    let Mode::Dialog(Dialog::Rename(p)) = &h.app.mode else {
        panic!()
    };
    assert_eq!(p.input.value(), "alpha");
    // unchanged title just closes
    assert!(runs(&h.code(KeyCode::Enter)).is_empty());
    assert_eq!(h.app.mode, Mode::Normal);
    h.key('R');
    h.ctrl('u');
    assert!(runs(&h.code(KeyCode::Enter)).is_empty());
    assert!(matches!(&h.app.mode, Mode::Dialog(Dialog::Rename(p)) if p.error.is_some()));
    h.typ("omega");
    let fx = h.code(KeyCode::Enter);
    assert_eq!(
        runs(&fx),
        vec![&Action::Rename {
            id: "a".into(),
            title: "omega".into()
        }]
    );
    // Esc closes even while busy; the result then shows as a flash
    h.code(KeyCode::Esc);
    assert_eq!(h.app.mode, Mode::Normal);
    h.done(
        req_of(&fx),
        Err("a session titled 'omega' already exists".into()),
    );
    assert!(
        h.app
            .flash
            .as_ref()
            .unwrap()
            .text
            .contains("already exists")
    );
}

#[test]
fn copy_name_copies_the_selected_title() {
    let mut h = H::new(three(), vec![]);
    assert!(h.app.offers(Cmd::CopyName));
    assert_eq!(h.key('y'), vec![Effect::Copy("alpha".into())]);
    // nothing is said before the clipboard answered
    assert!(h.app.flash.is_none());
    let flash = |h: &mut H, result| {
        let text = "alpha".to_string();
        h.app.update(Msg::Copied { text, result }, h.now);
        let f = h.app.flash.clone().unwrap();
        (f.text, f.level)
    };
    assert_eq!(
        flash(&mut h, Ok(Via::Tool)),
        ("copied alpha".into(), Level::Info)
    );
    assert_eq!(
        flash(&mut h, Ok(Via::Terminal)),
        ("copied alpha (through the terminal)".into(), Level::Info)
    );
    assert_eq!(
        flash(&mut h, Err("broken pipe".into())),
        ("copying alpha failed: broken pipe".into(), Level::Error)
    );
}

/// Titles are unique per group: a move into a group that has the title, or
/// a rename to a title the group has, fails in the core and the error stays
/// in the open dialog (typing clears it).
#[test]
fn title_clashes_are_shown_in_the_move_and_rename_dialogs() {
    let mut h = H::new(
        vec![
            sess("a", "shell", Some("work"), Status::Idle),
            sess("b", "shell", Some("play"), Status::Idle),
            sess("c", "docs", Some("work"), Status::Idle),
        ],
        vec![group("work"), group("play")],
    );
    let clash = "cannot move 'shell': a session titled 'shell' already exists in group 'play'; \
                 rename one of them first";
    let open_error = |h: &H| match &h.app.mode {
        Mode::Dialog(Dialog::Move(p) | Dialog::Rename(p)) => (p.error.clone(), p.busy),
        m => panic!("dialog closed: {m:?}"),
    };
    h.select_title("shell");
    h.key('m');
    h.ctrl('u');
    h.typ("play");
    let fx = h.code(KeyCode::Enter);
    assert_eq!(
        runs(&fx),
        vec![&Action::Move {
            id: "a".into(),
            group: Some("play".into())
        }]
    );
    h.done(req_of(&fx), Err(clash.into()));
    assert_eq!(open_error(&h), (Some(clash.to_string()), None));
    assert!(h.app.flash.is_none(), "shown in the dialog, not flashed");
    h.key('x');
    assert_eq!(open_error(&h).0, None);
    h.code(KeyCode::Esc);

    h.select_title("docs");
    h.key('R');
    h.ctrl('u');
    h.typ("shell");
    let fx = h.code(KeyCode::Enter);
    let taken = "a session titled 'shell' already exists in group 'work'";
    h.done(req_of(&fx), Err(taken.into()));
    assert_eq!(open_error(&h), (Some(taken.to_string()), None));
}

#[test]
fn move_dialog_completes_group_names_by_prefix() {
    let mut h = H::new(
        vec![sess("a", "alpha", None, Status::Idle)],
        vec![group("work"), group("play"), group("personal")],
    );
    h.key('m');
    h.typ("p");
    h.code(KeyCode::Tab);
    let value = |h: &H| match &h.app.mode {
        Mode::Dialog(Dialog::Move(p)) => p.input.value().to_string(),
        m => panic!("{m:?}"),
    };
    assert_eq!(value(&h), "personal");
    h.code(KeyCode::Tab);
    assert_eq!(value(&h), "play");
    h.code(KeyCode::Tab);
    assert_eq!(value(&h), "personal");
    h.code(KeyCode::BackTab);
    assert_eq!(value(&h), "play");
    let fx = h.code(KeyCode::Enter);
    assert_eq!(
        runs(&fx),
        vec![&Action::Move {
            id: "a".into(),
            group: Some("play".into())
        }]
    );
    // an empty group ungroups
    h.done(req_of(&fx), Ok(ActionOk::default()));
    h.key('m');
    h.ctrl('u');
    let fx = h.code(KeyCode::Enter);
    assert_eq!(
        runs(&fx),
        vec![&Action::Move {
            id: "a".into(),
            group: None
        }]
    );
}

// ----- key bindings ------------------------------------------------------------

fn key_of(s: &str) -> Key {
    Key::parse(s).unwrap()
}

/// A keymap from a `[keys]` table in TOML.
fn keymap(text: &str) -> Keymap {
    let t: std::collections::BTreeMap<String, toml::Value> = toml::from_str(text).unwrap();
    Keymap::from_config(&t)
}

fn saves(fx: &[Effect]) -> Vec<Vec<KeyEdit>> {
    fx.iter()
        .filter_map(|e| match e {
            Effect::SaveKeys(v) => Some(v.clone()),
            _ => None,
        })
        .collect()
}

fn edit(id: &str, keys: Option<&[&str]>) -> KeyEdit {
    (
        id.to_string(),
        keys.map(|k| k.iter().map(|s| s.to_string()).collect()),
    )
}

impl H {
    fn press(&mut self, key: &str) -> Vec<Effect> {
        self.send(key_of(key).event())
    }

    /// Open the keybinding screen with `cmd` selected.
    fn keys_at(&mut self, cmd: Cmd) {
        self.key('?');
        assert!(
            matches!(self.app.mode, Mode::Keys(_)),
            "{:?}",
            self.app.mode
        );
        for _ in 0..self.listed_before(cmd) {
            self.code(KeyCode::Down);
        }
        assert_eq!(self.view().cmd(), cmd);
    }

    /// The actions the keybinding screen lists before `cmd`.
    fn listed_before(&self, cmd: Cmd) -> usize {
        keys::ACTIONS[..cmd as usize]
            .iter()
            .filter(|d| self.app.action_listed(d.cmd))
            .count()
    }

    fn view(&self) -> KeysView {
        match &self.app.mode {
            Mode::Keys(v) => v.clone(),
            m => panic!("not on the keybinding screen: {m:?}"),
        }
    }

    fn notice(&self) -> String {
        self.view().notice.map(|n| n.0).unwrap_or_default()
    }

    /// The runtime's answer to a save.
    fn saved(&mut self, fx: &[Effect], result: Result<String, String>) -> Vec<Effect> {
        let edits = saves(fx).pop().expect("a SaveKeys effect");
        self.app.update(Msg::KeysSaved { edits, result }, self.now)
    }
}

#[test]
fn rebound_keys_trigger_their_action_and_the_old_keys_do_not() {
    let mut h = H::new(three(), vec![]);
    h.app.set_keymap(keymap(
        r#"
restart = "ctrl+r"
ack = ""
down = "ctrl+j"
"#,
    ));
    assert!(h.app.flash.is_none(), "no problems, no notice");
    assert_eq!(runs(&h.press("ctrl+r")), vec![&Action::Restart("a".into())]);
    assert!(h.app.pending.contains_key("a"));
    h.app.pending.clear();
    // the old key and the unbound action do nothing (no flash either)
    assert!(h.press("r").is_empty());
    assert!(h.press("a").is_empty());
    assert!(h.app.pending.is_empty());
    assert!(h.app.flash.is_none());
    // navigation follows the keymap too
    h.key('j');
    assert_eq!(h.selected(), "alpha");
    h.press("ctrl+j");
    assert_eq!(h.selected(), "beta");
    // the rest keeps its defaults
    assert_eq!(h.key('q'), vec![Effect::Quit]);
}

#[test]
fn problems_in_keys_are_announced_at_startup() {
    let mut h = H::new(three(), vec![]);
    h.app.set_keymap(keymap(
        r#"
qiut = "q"
stop = "bogus"
"#,
    ));
    let fl = h.app.flash.clone().unwrap();
    assert_eq!(fl.level, Level::Error);
    assert!(
        fl.text
            .starts_with("config [keys]: 'qiut' is not an action"),
        "{}",
        fl.text
    );
    assert!(fl.text.contains("more; ? lists them"), "{}", fl.text);
    // still usable: the defaults stand in
    assert_eq!(runs(&h.key('x')), vec![&Action::Stop("a".into())]);
    // and the keybinding screen lists them
    h.key('?');
    assert!(!h.app.keymap.problems().is_empty());
}

#[test]
fn the_keys_screen_opens_and_always_closes() {
    let mut h = H::new(three(), vec![]);
    h.key('?');
    assert_eq!(h.view(), KeysView::default());
    // navigation is the screen's own (it does not reach the list), and
    // uses no plain character
    h.code(KeyCode::Down);
    h.press("ctrl+n");
    assert_eq!(h.view().selected, 2);
    assert_eq!(h.selected(), "alpha");
    h.press("ctrl+p");
    assert_eq!(h.view().selected, 1);
    h.code(KeyCode::End);
    assert_eq!(h.view().selected, keys::ACTIONS.len() - 1);
    h.code(KeyCode::Up);
    h.code(KeyCode::PageUp);
    h.code(KeyCode::Home);
    assert_eq!(h.view().selected, 0);
    h.code(KeyCode::PageDown);
    assert_eq!(h.view().selected, 10);
    h.code(KeyCode::Home);
    // Esc and the key that opened it close it; nothing else happened
    for close in ["esc", "?"] {
        if !matches!(h.app.mode, Mode::Keys(_)) {
            h.key('?');
        }
        let fx = h.press(close);
        assert!(fx.is_empty(), "{close}: {fx:?}");
        assert_eq!(h.app.mode, Mode::Normal, "{close}");
    }
    assert!(h.app.pending.is_empty());
    // q is a key like any other there: it would move to Move down (asks)
    h.key('?');
    assert!(h.key('q').is_empty());
    assert!(matches!(
        h.view().state,
        KeysState::Conflict {
            owner: Cmd::Quit,
            ..
        }
    ));
    h.code(KeyCode::Esc);
    h.code(KeyCode::Esc);
    assert_eq!(h.app.mode, Mode::Normal);
    assert_eq!(h.app.keymap, Keymap::default());
    // a rebound `keys` opens it, the old key no longer does
    h.app.set_keymap(keymap(r#"keys = "f1""#));
    assert!(h.key('?').is_empty());
    assert_eq!(h.app.mode, Mode::Normal);
    h.press("f1");
    assert!(matches!(h.app.mode, Mode::Keys(_)));
    h.press("f1");
    assert_eq!(h.app.mode, Mode::Normal);
    // ^c quits from it (while it asks for a key, ^c is that key: see
    // ctrl_c_can_be_captured_and_taken_from_the_quit_of_every_screen)
    h.press("f1");
    assert_eq!(h.ctrl('c'), vec![Effect::Quit]);
}

#[test]
fn any_other_key_binds_the_selected_action_directly() {
    let mut h = H::new(three(), vec![]);
    h.keys_at(Cmd::Restart);
    // no Enter needed: the key is bound as if after Enter
    let fx = h.press("ctrl+t");
    assert_eq!(saves(&fx), vec![vec![edit("restart", Some(&["ctrl+t"]))]]);
    assert_eq!(h.view().state, KeysState::Browse);
    assert_eq!(h.notice(), "Restart: ^t");
    // characters, digits, symbols and F-keys too; each replaces the keys
    for (k, label) in [
        ("R", "R"),
        ("7", "7"),
        ("%", "%"),
        ("f6", "F6"),
        ("alt+r", "M-r"),
    ] {
        let mut fx = h.press(k);
        if k == "R" {
            // R is Rename's: that asks first
            assert!(matches!(
                h.view().state,
                KeysState::Conflict {
                    owner: Cmd::Rename,
                    ..
                }
            ));
            fx = h.code(KeyCode::Enter);
            assert!(h.app.keymap.keys(Cmd::Rename).is_empty());
            assert!(
                h.notice()
                    .starts_with("R moved from Rename session or group to Restart")
            );
        } else {
            assert_eq!(h.notice(), format!("Restart: {label}"));
        }
        assert_eq!(saves(&fx).len(), 1, "{k}");
        assert_eq!(h.app.keymap.keys(Cmd::Restart), [key_of(k)], "{k}");
        let want = key_of(k).config_string();
        assert_eq!(h.app.keymap.config_value(Cmd::Restart), Some(vec![want]));
    }
    // the same key again: nothing to do
    assert!(saves(&h.press("alt+r")).is_empty());
    assert!(h.notice().contains("already does this"), "{}", h.notice());
    // keys that cannot be bound are ignored or refused, never bound
    assert!(saves(&h.send(KeyEvent::new(KeyCode::CapsLock, KeyModifiers::NONE))).is_empty());
    assert!(saves(&h.send(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::SUPER))).is_empty());
    assert_eq!(h.app.keymap.keys(Cmd::Restart), [key_of("alt+r")]);
}

#[test]
fn letters_bind_instead_of_running_screen_commands() {
    // the report: rename unbound, then r on Rename reset it to R
    let mut h = H::new(three(), vec![]);
    h.app.set_keymap(keymap(r#"rename = """#));
    h.keys_at(Cmd::Rename);
    assert!(saves(&h.key('r')).is_empty());
    assert_eq!(
        h.view().state,
        KeysState::Conflict {
            key: key_of("r"),
            add: false,
            owner: Cmd::Restart
        }
    );
    // Enter moves r from Restart to Rename
    let fx = h.code(KeyCode::Enter);
    assert_eq!(
        saves(&fx),
        vec![vec![
            edit("restart", Some(&[])),
            edit("rename", Some(&["r"]))
        ]]
    );
    assert_eq!(h.app.keymap.keys(Cmd::Rename), [key_of("r")]);
    // R, a and other old command letters bind too, never reset or add
    let mut h = H::new(three(), vec![]);
    h.keys_at(Cmd::Stop);
    for (c, owner) in [('r', Cmd::Restart), ('R', Cmd::Rename), ('a', Cmd::Ack)] {
        assert!(saves(&h.key(c)).is_empty());
        assert!(
            matches!(h.view().state, KeysState::Conflict { owner: o, .. } if o == owner),
            "{c}: {:?}",
            h.view().state
        );
        h.key('n');
    }
    for c in ['j', 'k', 'g', 'G'] {
        let before = h.view().selected;
        h.key(c);
        assert_eq!(h.view().selected, before, "{c} no longer moves");
        if matches!(h.view().state, KeysState::Conflict { .. }) {
            h.code(KeyCode::Esc);
        }
    }
    assert_eq!(h.app.keymap, Keymap::default());
    // a free letter is bound at once
    let fx = h.key('X');
    assert_eq!(saves(&fx), vec![vec![edit("stop", Some(&["X"]))]]);
    // to bind the key that closes the screen, Enter first
    h.key('?');
    assert_eq!(h.app.mode, Mode::Normal, "? closes");
}

#[test]
fn capturing_a_key_rebinds_saves_and_applies_at_once() {
    let mut h = H::new(three(), vec![]);
    h.keys_at(Cmd::Restart);
    assert!(h.code(KeyCode::Enter).is_empty());
    assert_eq!(h.view().state, KeysState::Capture { add: false });
    let fx = h.press("ctrl+r");
    assert_eq!(saves(&fx), vec![vec![edit("restart", Some(&["ctrl+r"]))]]);
    assert_eq!(h.view().state, KeysState::Browse);
    assert_eq!(h.notice(), "Restart: ^r");
    assert_eq!(h.app.keymap.keys(Cmd::Restart), [key_of("ctrl+r")]);
    // saved: the notice says where
    h.saved(&fx, Ok("~/.config/agent-swarm/config.toml".into()));
    assert_eq!(
        h.notice(),
        "Restart: ^r · saved to ~/.config/agent-swarm/config.toml"
    );
    // Tab: add a key to the action's keys
    h.code(KeyCode::Tab);
    assert_eq!(h.view().state, KeysState::Capture { add: true });
    let fx = h.press("f5");
    // only what changed since the last save is written
    assert_eq!(
        saves(&fx),
        vec![vec![edit("restart", Some(&["ctrl+r", "f5"]))]]
    );
    // a key it has already: nothing to do
    h.code(KeyCode::Tab);
    assert!(saves(&h.press("f5")).is_empty());
    assert!(h.notice().contains("already does this"), "{}", h.notice());
    // in effect at once
    h.code(KeyCode::Esc);
    assert_eq!(h.app.mode, Mode::Normal);
    assert_eq!(runs(&h.press("f5")), vec![&Action::Restart("a".into())]);
    h.app.pending.clear();
    assert!(runs(&h.key('r')).is_empty());
}

#[test]
fn esc_cancels_a_capture_then_closes_the_screen() {
    let mut h = H::new(three(), vec![]);
    h.keys_at(Cmd::Stop);
    h.code(KeyCode::Enter);
    let fx = h.code(KeyCode::Esc);
    assert!(fx.is_empty(), "{fx:?}");
    assert_eq!(h.view().state, KeysState::Browse);
    assert!(h.notice().contains("cancelled"), "{}", h.notice());
    assert_eq!(h.app.keymap, Keymap::default());
    h.code(KeyCode::Esc);
    assert_eq!(h.app.mode, Mode::Normal);
    // q is captured like any key (it does not close the screen there)
    h.keys_at(Cmd::Stop);
    h.code(KeyCode::Enter);
    h.key('q');
    let v = h.view();
    assert!(matches!(
        v.state,
        KeysState::Conflict {
            owner: Cmd::Quit,
            ..
        }
    ));
}

/// `quit_anywhere` (ctrl+c by default) is an action like the others:
/// unbound, ctrl+c does nothing; rebound, its key quits from every screen.
#[test]
fn the_quit_of_every_screen_follows_its_binding() {
    let mut h = H::new(three(), vec![]);
    h.app.set_keymap(keymap(r#"quit_anywhere = """#));
    assert!(h.ctrl('c').is_empty());
    h.key('/');
    assert!(h.ctrl('c').is_empty());
    assert!(matches!(h.app.mode, Mode::Filter(_)), "still typing");
    h.code(KeyCode::Esc);
    // q still quits from the list
    assert_eq!(h.key('q'), vec![Effect::Quit]);
    // another key: from the list, a dialog, the filter
    h.app.set_keymap(keymap(r#"quit_anywhere = "alt+q""#));
    assert!(h.ctrl('c').is_empty());
    assert_eq!(h.press("alt+q"), vec![Effect::Quit]);
    h.key('R');
    assert_eq!(h.press("alt+q"), vec![Effect::Quit]);
    h.code(KeyCode::Esc);
    h.key('/');
    assert_eq!(h.press("alt+q"), vec![Effect::Quit]);
}

/// On the keybinding screen ctrl+c quits like everywhere, except while a
/// key is asked for: there it is a key like any other, which the quit of
/// every screen has.
#[test]
fn ctrl_c_can_be_captured_and_taken_from_the_quit_of_every_screen() {
    let mut h = H::new(three(), vec![]);
    h.keys_at(Cmd::Stop);
    assert_eq!(h.ctrl('c'), vec![Effect::Quit]);
    h.code(KeyCode::Enter);
    let fx = h.ctrl('c');
    assert!(fx.is_empty(), "{fx:?}");
    assert_eq!(
        h.view().state,
        KeysState::Conflict {
            key: key_of("ctrl+c"),
            add: false,
            owner: Cmd::QuitAnywhere
        }
    );
    let fx = h.key('y');
    assert_eq!(
        saves(&fx),
        vec![vec![
            edit("quit_anywhere", Some(&[])),
            edit("stop", Some(&["ctrl+c"]))
        ]]
    );
    h.saved(&fx, Ok("~/.config/agent-swarm/config.toml".into()));
    assert_eq!(h.app.keymap.keys(Cmd::Stop), [key_of("ctrl+c")]);
    assert!(h.app.keymap.keys(Cmd::QuitAnywhere).is_empty());
    assert!(h.app.keymap.problems().is_empty());
    // the quit of every screen takes no key a screen needs
    h.code(KeyCode::Esc);
    h.keys_at(Cmd::QuitAnywhere);
    h.code(KeyCode::Enter);
    assert!(saves(&h.key('z')).is_empty());
    assert!(h.notice().contains("ctrl/alt"), "{}", h.notice());
    h.code(KeyCode::Enter);
    let fx = h.press("f10");
    assert_eq!(
        saves(&fx),
        vec![vec![edit("quit_anywhere", Some(&["f10"]))]]
    );
    h.code(KeyCode::Esc);
    assert_eq!(h.press("f10"), vec![Effect::Quit]);
}

#[test]
fn a_taken_key_asks_and_moves_only_when_confirmed() {
    let mut h = H::new(three(), vec![]);
    h.keys_at(Cmd::Restart);
    h.code(KeyCode::Enter);
    let fx = h.key('x');
    assert!(saves(&fx).is_empty(), "nothing changes before the answer");
    assert_eq!(
        h.view().state,
        KeysState::Conflict {
            key: key_of("x"),
            add: false,
            owner: Cmd::Stop
        }
    );
    // other keys keep asking; Esc (or n) keeps the key where it was
    h.key('z');
    assert!(matches!(h.view().state, KeysState::Conflict { .. }));
    h.code(KeyCode::Esc);
    assert_eq!(h.view().state, KeysState::Browse);
    assert!(h.notice().contains("stays with Stop"), "{}", h.notice());
    assert_eq!(h.app.keymap, Keymap::default());
    h.code(KeyCode::Enter);
    h.key('x');
    h.key('n');
    assert_eq!(h.app.keymap, Keymap::default());
    // Enter (or y) moves it
    h.code(KeyCode::Enter);
    h.key('x');
    let fx = h.code(KeyCode::Enter);
    assert_eq!(
        saves(&fx),
        vec![vec![edit("stop", Some(&[])), edit("restart", Some(&["x"])),]]
    );
    assert_eq!(
        h.notice(),
        "x moved from Stop to Restart (Stop is unbound now)"
    );
    assert!(h.app.keymap.keys(Cmd::Stop).is_empty());
    assert!(
        h.app.keymap.problems().is_empty(),
        "resolved, not a conflict"
    );
    // a direct key asks the same way
    h.code(KeyCode::Down); // Delete
    assert!(saves(&h.key('x')).is_empty());
    assert!(matches!(
        h.view().state,
        KeysState::Conflict {
            owner: Cmd::Restart,
            ..
        }
    ));
    h.key('n');
    assert_eq!(h.app.keymap.keys(Cmd::Restart), [key_of("x")]);
    h.code(KeyCode::Esc);
    assert_eq!(runs(&h.key('x')), vec![&Action::Restart("a".into())]);
}

#[test]
fn the_keys_action_can_be_rebound_but_never_unbound() {
    let mut h = H::new(three(), vec![]);
    h.keys_at(Cmd::Keys);
    assert!(saves(&h.code(KeyCode::Backspace)).is_empty());
    assert!(h.notice().contains("cannot be unbound"), "{}", h.notice());
    assert_eq!(h.app.keymap.keys(Cmd::Keys), [key_of("?")]);
    // its only key cannot be taken by another action either (Enter first:
    // pressed directly it closes the screen)
    h.code(KeyCode::Home);
    for _ in 0..h.listed_before(Cmd::Quit) {
        h.code(KeyCode::Down);
    }
    h.code(KeyCode::Enter);
    assert!(saves(&h.key('?')).is_empty());
    assert!(h.notice().contains("only key of"), "{}", h.notice());
    assert_eq!(h.view().state, KeysState::Browse);
    // the filter input's way out neither
    h.code(KeyCode::End);
    h.code(KeyCode::Up);
    assert_eq!(h.view().cmd(), Cmd::FilterClear);
    h.code(KeyCode::Backspace);
    assert_eq!(h.app.keymap.keys(Cmd::FilterClear), [key_of("esc")]);
    // rebinding works; the new key closes the screen and opens it again
    h.code(KeyCode::Home);
    for _ in 0..Cmd::Keys as usize {
        h.code(KeyCode::Down);
    }
    h.code(KeyCode::Enter);
    let fx = h.press("f1");
    assert_eq!(saves(&fx), vec![vec![edit("keys", Some(&["f1"]))]]);
    h.press("f1");
    assert_eq!(h.app.mode, Mode::Normal);
    assert!(h.key('?').is_empty());
    assert_eq!(h.app.mode, Mode::Normal);
    h.press("f1");
    assert!(matches!(h.app.mode, Mode::Keys(_)));
}

#[test]
fn unbinding_hides_the_action_and_saves_an_empty_entry() {
    let mut h = H::new(three(), vec![]);
    h.keys_at(Cmd::Ack);
    let fx = h.code(KeyCode::Backspace);
    assert_eq!(saves(&fx), vec![vec![edit("ack", Some(&[]))]]);
    assert!(h.app.keymap.keys(Cmd::Ack).is_empty());
    assert!(h.app.keymap.label(Cmd::Ack).is_none());
    assert!(
        saves(&h.code(KeyCode::Backspace)).is_empty(),
        "already unbound"
    );
    h.code(KeyCode::Esc);
    assert!(runs(&h.key('a')).is_empty());
    // Delete brings the default back
    h.keys_at(Cmd::Ack);
    let fx = h.code(KeyCode::Delete);
    assert_eq!(saves(&fx), vec![vec![edit("ack", None)]]);
    assert_eq!(h.app.keymap.keys(Cmd::Ack), [key_of("a")]);
}

#[test]
fn reset_one_and_reset_all() {
    let mut h = H::new(three(), vec![]);
    h.keys_at(Cmd::Stop);
    h.code(KeyCode::Enter);
    h.key('X');
    assert_eq!(h.app.keymap.keys(Cmd::Stop), [key_of("X")]);
    // Delete: back to the default, the entry goes
    let fx = h.code(KeyCode::Delete);
    assert_eq!(saves(&fx), vec![vec![edit("stop", None)]]);
    assert_eq!(h.app.keymap.keys(Cmd::Stop), [key_of("x")]);
    assert_eq!(h.notice(), "Stop: back to x");
    assert!(
        saves(&h.code(KeyCode::Delete)).is_empty(),
        "already the default"
    );
    // a default another action uses now: refused, not a silent conflict
    h.code(KeyCode::Up); // Start
    h.code(KeyCode::Enter);
    h.key('x');
    h.code(KeyCode::Enter); // Start takes x from Stop
    h.code(KeyCode::Down); // Stop
    assert!(saves(&h.code(KeyCode::Delete)).is_empty());
    assert!(h.notice().contains("cannot reset 'Stop'"), "{}", h.notice());
    assert!(h.app.keymap.problems().is_empty());
    // ^r asks; n keeps everything
    h.press("ctrl+r");
    assert_eq!(h.view().state, KeysState::ResetAll);
    assert!(saves(&h.key('n')).is_empty());
    assert_eq!(h.app.keymap.keys(Cmd::Start), [key_of("x")]);
    // ^r, y: every action back to its default
    h.press("ctrl+r");
    let fx = h.key('y');
    let all = saves(&fx).pop().unwrap();
    assert!(all.iter().all(|(_, v)| v.is_none()), "{all:?}");
    assert!(all.iter().any(|(id, _)| id == "start"));
    assert!(all.iter().any(|(id, _)| id == "stop"));
    assert_eq!(h.app.keymap, Keymap::default());
    assert!(h.notice().contains("every key is back to its default"));
    h.press("ctrl+r");
    h.code(KeyCode::Enter);
    assert!(
        h.notice().contains("already has its default"),
        "{}",
        h.notice()
    );
}

#[test]
fn printable_keys_are_refused_for_the_filter_input() {
    let mut h = H::new(three(), vec![]);
    h.keys_at(Cmd::FilterDown);
    h.code(KeyCode::Enter);
    assert!(saves(&h.key('j')).is_empty());
    assert!(
        h.notice().contains("typed into the filter"),
        "{}",
        h.notice()
    );
    // pressed directly: refused the same way
    assert!(saves(&h.key('k')).is_empty());
    assert!(h.notice().contains("k would be typed into the filter"));
    h.code(KeyCode::Enter);
    let fx = h.press("ctrl+j");
    assert_eq!(
        saves(&fx),
        vec![vec![edit("filter_down", Some(&["ctrl+j"]))]]
    );
    // the filter input uses it; j is typed
    h.code(KeyCode::Esc);
    h.key('/');
    h.key('j');
    assert_eq!(h.app.filter, "j");
    h.code(KeyCode::Backspace);
    h.press("ctrl+j");
    assert_eq!(h.selected(), "beta");
    assert_eq!(h.app.filter, "");
}

#[test]
fn a_failed_save_is_reported_and_retried_with_the_next_change() {
    let mut h = H::new(three(), vec![]);
    h.keys_at(Cmd::Stop);
    h.code(KeyCode::Enter);
    let fx = h.key('X');
    h.saved(&fx, Err("permission denied".into()));
    assert_eq!(h.notice(), "keys not saved: permission denied");
    assert_eq!(h.view().notice.unwrap().1, Level::Error);
    // the change stays in effect, and goes out with the next save
    assert_eq!(h.app.keymap.keys(Cmd::Stop), [key_of("X")]);
    h.code(KeyCode::Down); // Restart
    h.code(KeyCode::Enter);
    let fx = h.key('Y');
    assert_eq!(
        saves(&fx),
        vec![vec![
            edit("stop", Some(&["X"])),
            edit("restart", Some(&["Y"]))
        ]]
    );
    h.saved(&fx, Ok("config.toml".into()));
    h.code(KeyCode::Up);
    h.code(KeyCode::Enter);
    let fx = h.key('Z');
    assert_eq!(saves(&fx), vec![vec![edit("stop", Some(&["Z"]))]]);
    // a result arriving after the screen closed is a flash
    h.code(KeyCode::Esc);
    h.saved(&fx, Err("disk full".into()));
    assert!(h.app.flash.as_ref().unwrap().text.contains("disk full"));
}

#[test]
fn the_filter_input_follows_its_keymap() {
    let mut h = H::new(three(), vec![]);
    h.app.set_keymap(keymap(
        r#"
filter_keep = "f2"
filter_clear = "f3"
"#,
    ));
    h.key('/');
    h.typ("gam");
    assert_eq!(h.titles(), vec!["gamma"]);
    // Enter and Esc are no longer the filter's: nothing happens
    h.code(KeyCode::Enter);
    h.code(KeyCode::Esc);
    assert!(matches!(h.app.mode, Mode::Filter(_)));
    assert_eq!(h.app.filter, "gam");
    h.press("f2");
    assert_eq!(h.app.mode, Mode::Normal);
    assert_eq!(h.app.filter, "gam");
    h.key('/');
    h.press("f3");
    assert_eq!(h.app.mode, Mode::Normal);
    assert_eq!(h.app.filter, "");
}

#[test]
fn jump_to_waiting_expands_collapsed_groups() {
    let mut s = vec![
        sess("a", "alpha", Some("g1"), Status::Idle),
        sess("b", "beta", Some("g2"), Status::Waiting),
        sess("c", "gamma", Some("g2"), Status::Idle),
    ];
    s[2].status = Status::Idle;
    let mut h = H::new(s, vec![group("g1"), group("g2")]);
    h.key('w');
    assert_eq!(h.selected(), "beta");
    h.key('h'); // collapse g2
    h.key('g');
    assert_eq!(h.titles(), vec!["#g1", "alpha", "+g2"]);
    let fx = h.key('w');
    assert_eq!(h.selected(), "beta");
    assert_eq!(h.titles(), vec!["#g1", "alpha", "#g2", "beta", "gamma"]);
    assert_eq!(
        runs(&fx),
        vec![&Action::SetCollapsed {
            group: "g2".into(),
            collapsed: false
        }]
    );
    let mut h = H::new(three(), vec![]);
    h.key('w');
    assert!(h.app.flash.as_ref().unwrap().text.contains("no session"));
}

#[test]
fn worker_death_is_reported_permanently() {
    let mut h = H::new(three(), vec![]);
    h.app.update(Msg::WorkerDied("status".into()), h.now);
    assert!(h.app.fatal.as_ref().unwrap().contains("status"));
}

// ----- redraw discipline -------------------------------------------------------

#[test]
fn unchanged_status_updates_do_not_redraw() {
    let mut h = H::new(three(), vec![]);
    h.app.dirty = false;
    h.status(three(), vec![]);
    assert!(!h.app.dirty, "an identical pass must not cause a redraw");
    let mut s = three();
    s[0].status = Status::Waiting;
    h.status(s, vec![]);
    assert!(h.app.dirty);
    h.app.dirty = false;
    // a tmux error appearing is visible
    h.app.update(
        Msg::Status(Box::new(StatusUpdate {
            sessions: None,
            groups: None,
            snapshot: None,
            tmux_error: Some("tmux list-panes timed out".into()),
            error: None,
            elapsed: Duration::from_millis(5000),
            deaths: None,
            recover: None,
        })),
        h.now,
    );
    assert!(h.app.dirty);
    assert!(h.app.tmux_error.is_some());
    assert_eq!(h.app.sessions.len(), 3, "a failed pass keeps the list");
}

#[test]
fn age_labels_schedule_a_redraw_when_their_text_changes() {
    let mut s = three();
    for x in &mut s {
        x.status_updated_at = WALL0 - 10 * 60_000; // 10 minutes ago
    }
    // narrow: no preview, so the age labels are the only timer
    let mut h = H::sized(s.clone(), vec![], (60, 20));
    // snapshot activity is a minute old, so labels read "1m": next change at 2m
    let deadline = h.app.next_deadline().unwrap();
    let wait = deadline.duration_since(h.now.mono);
    assert!(wait <= Duration::from_secs(60), "{wait:?}");
    assert!(wait >= Duration::from_secs(59), "{wait:?}");
    h.app.dirty = false;
    h.advance(30_000);
    assert!(!h.app.dirty);
    h.advance(30_000);
    assert!(h.app.dirty);
}

/// Absurd stored times (an imported `last_activity_at` of i64::MAX) must
/// neither overflow (a panic in debug builds) nor make the age timer fire
/// immediately forever (a busy redraw loop in release builds).
#[test]
fn absurd_timestamps_neither_overflow_nor_busy_loop() {
    let mut s = three();
    s[0].last_activity_at = Some(i64::MAX);
    s[1].status_updated_at = i64::MIN + 1;
    s[2].created_at = i64::MAX;
    let mut h = H::sized(s, vec![], (60, 20));
    h.advance(1_000);
    let deadline = h.app.next_deadline().unwrap();
    assert!(
        deadline > h.now.mono,
        "the age timer must not be due already"
    );
    // and the list renders
    let mut t = ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, 20)).unwrap();
    t.draw(|f| crate::tui::view::render(&h.app, f)).unwrap();
}

// ----- preview -----------------------------------------------------------------

#[test]
fn preview_is_debounced_and_captures_the_settled_selection() {
    let mut h = H::new(three(), vec![]);
    // first selection: capture after the debounce, not before
    assert!(captures(&h.advance(50)).is_empty());
    let fx = h.advance(60);
    let c = captures(&fx);
    assert_eq!(c.len(), 1);
    assert_eq!(c[0].id, "a");
    assert_eq!(c[0].tmux_session, "as-a");
    assert_eq!(c[0].lines, h.app.preview_lines().unwrap());
    // fast scrolling: nothing until the selection settles
    h.key('j');
    assert!(captures(&h.advance(40)).is_empty());
    h.key('k');
    h.key('j');
    assert!(captures(&h.advance(60)).is_empty(), "in flight / debounced");
    // the old capture returns: the new target is captured next
    let fx = h.app.update(
        Msg::Preview(Box::new(PreviewUpdate {
            id: "a".into(),
            result: Ok(crate::tui::ansi::parse("hello")),
            activity: c[0].activity,
            captured_at_ms: h.now.wall_ms,
            lines: c[0].lines,
            recorded: false,
        })),
        h.now,
    );
    assert!(captures(&fx).is_empty());
    let fx = h.advance(100);
    let c = captures(&fx);
    assert_eq!(c.len(), 1);
    assert_eq!(c[0].id, "b");
    assert!(h.app.preview.cache.contains_key(&SessionKey::local("a")));
}

#[test]
fn stopped_sessions_are_not_captured() {
    let mut h = H::new(three(), vec![]);
    h.key('G'); // gamma, stopped, no pane
    let fx = h.advance(500);
    assert!(captures(&fx).is_empty());
    assert!(h.app.next_deadline().is_none_or(|d| d > h.now.mono));
}

fn deliver(h: &mut H, c: &CaptureRequest, text: &str) -> Vec<Effect> {
    let u = PreviewUpdate {
        id: c.id.clone(),
        result: Ok(crate::tui::ansi::parse(text)),
        activity: c.activity,
        captured_at_ms: h.now.wall_ms,
        lines: c.lines,
        recorded: false,
    };
    h.app.update(Msg::Preview(Box::new(u)), h.now)
}

#[test]
fn preview_refresh_is_skipped_while_the_pane_is_quiet() {
    // activity a minute ago: one capture, then nothing until activity changes
    let mut h = H::new(three(), vec![]);
    let c = captures(&h.advance(150))[0].clone();
    deliver(&mut h, &c, "quiet");
    assert!(h.app.preview.due.is_none(), "quiet pane: no polling");
    for _ in 0..10 {
        assert!(captures(&h.advance(500)).is_empty());
    }
    // an identical pass changes nothing
    assert!(captures(&h.status(three(), vec![])).is_empty());
    // a pass showing new activity triggers a capture right away
    let snap = snapshot(&three(), h.now.wall_ms / 1000);
    let fx = h.status_with(three(), vec![], Some(snap));
    let c2 = captures(&fx);
    assert_eq!(c2.len(), 1);
    assert_eq!(c2[0].activity, h.now.wall_ms / 1000);
}

#[test]
fn reselecting_a_fresh_preview_does_not_capture_again() {
    let mut h = H::new(three(), vec![]);
    let c = captures(&h.advance(150))[0].clone();
    // captured well after the (minute old) activity second: fresh
    deliver(&mut h, &c, "alpha screen");
    h.key('j');
    let c = captures(&h.advance(150))[0].clone();
    assert_eq!(c.id, "b");
    deliver(&mut h, &c, "beta screen");
    h.key('k');
    assert_eq!(h.selected(), "alpha");
    assert!(captures(&h.advance(150)).is_empty());
    assert!(h.app.preview.cache.contains_key(&SessionKey::local("a")));
}

#[test]
fn a_capture_taken_within_the_activity_second_is_repeated() {
    let s = three();
    let mut h = H::new(vec![], vec![]);
    // activity "now" (same second as the capture)
    h.status_with(s.clone(), vec![], Some(snapshot(&s, WALL0 / 1000)));
    let c = captures(&h.advance(150))[0].clone();
    deliver(&mut h, &c, "partial");
    let fx = h.advance(500);
    assert_eq!(
        captures(&fx).len(),
        1,
        "output later in that second may be missing"
    );
}

#[test]
fn active_panes_refresh_every_500ms() {
    let s = three();
    let now_s = WALL0 / 1000;
    let mut h = H::new(vec![], vec![]);
    h.status_with(s.clone(), vec![], Some(snapshot(&s, now_s)));
    let c = captures(&h.advance(150))[0].clone();
    deliver(&mut h, &c, "busy");
    assert!(h.app.preview.due.is_some(), "recent activity keeps polling");
    assert!(captures(&h.advance(400)).is_empty());
    let c = captures(&h.advance(150))[0].clone();
    // even after the activity second ended (the stamp lags a pass behind)
    deliver(&mut h, &c, "busy 2");
    let c = captures(&h.advance(500))[0].clone();
    deliver(&mut h, &c, "busy 3");
    let c = captures(&h.advance(500))[0].clone();
    deliver(&mut h, &c, "busy 4");
    // quiet for 5 s: polling stops
    for _ in 0..10 {
        if let Some(c) = captures(&h.advance(500)).first().copied().cloned() {
            deliver(&mut h, &c, "busy");
        }
    }
    assert!(h.app.preview.due.is_none(), "quiet pane: polling stopped");
    assert!(captures(&h.advance(2_000)).is_empty());
}

#[test]
fn capture_errors_and_resize() {
    let mut h = H::new(three(), vec![]);
    let c = captures(&h.advance(150))[0].clone();
    h.app.update(
        Msg::Preview(Box::new(PreviewUpdate {
            id: c.id.clone(),
            result: Err(PreviewError::NotRunning),
            activity: c.activity,
            captured_at_ms: h.now.wall_ms,
            lines: c.lines,
            recorded: false,
        })),
        h.now,
    );
    assert_eq!(
        h.app.preview.cache[&SessionKey::local("a")].error,
        Some(PreviewError::NotRunning)
    );
    // a bigger preview area needs more lines: recapture after resize
    h.app.update(Msg::Resize(160, 60), h.now);
    let fx = h.advance(150);
    let c = captures(&fx);
    assert_eq!(c.len(), 1);
    assert_eq!(c[0].lines, h.app.preview_lines().unwrap());
    // no preview pane on a narrow terminal: no captures at all
    let mut h = H::sized(three(), vec![], (60, 20));
    assert!(captures(&h.advance(1_000)).is_empty());
}

#[test]
fn a_lost_capture_is_retried() {
    let mut h = H::new(three(), vec![]);
    assert_eq!(captures(&h.advance(150)).len(), 1);
    assert!(captures(&h.advance(5_000)).is_empty());
    let fx = h.advance(16_000);
    assert_eq!(captures(&fx).len(), 1);
}

#[test]
fn no_busy_loop_while_a_capture_is_in_flight() {
    let mut h = H::new(three(), vec![]);
    assert_eq!(captures(&h.advance(150)).len(), 1);
    // the selection moves and settles while the capture hangs
    h.key('j');
    h.advance(300);
    assert!(!h.app.preview.in_flight.is_empty());
    let d = h.app.next_deadline().expect("in-flight timeout");
    assert!(
        d > h.now.mono + Duration::from_secs(5),
        "deadline must not be in the past: {:?}",
        d.saturating_duration_since(h.now.mono)
    );
}

#[test]
fn a_second_action_on_a_busy_session_is_refused() {
    let mut h = H::new(three(), vec![]);
    let fx = h.key('s');
    assert_eq!(runs(&fx).len(), 1);
    assert!(runs(&h.key('s')).is_empty());
    assert!(runs(&h.key('x')).is_empty());
    assert!(h.app.flash.as_ref().unwrap().text.contains("busy"));
    h.done(req_of(&fx), Ok(ActionOk::default()));
    assert_eq!(runs(&h.key('x')).len(), 1);
}

#[test]
fn without_other_machines_a_start_finished_after_the_user_moved_on_does_not_attach() {
    let attach = |id: &str| {
        Ok(ActionOk {
            attach: Some(id.into()),
            ..ActionOk::default()
        })
    };
    let mut h = H::new(three(), vec![]);
    assert!(!h.app.hosts_shown());
    // another row selected meanwhile
    h.select_title("gamma");
    h.code(KeyCode::Enter);
    let r = req_of(&h.key('y'));
    h.select_title("alpha");
    let fx = h.done(r, attach("c"));
    assert!(!fx.iter().any(|e| matches!(e, Effect::Attach(_))), "{fx:?}");
    assert_eq!(h.selected(), "alpha");
    assert_eq!(
        h.app.flash.as_ref().map(|f| f.text.as_str()),
        Some("'gamma' started; Enter attaches")
    );
    // the filter opened meanwhile: it stays open
    h.select_title("gamma");
    h.code(KeyCode::Enter);
    let r = req_of(&h.key('y'));
    h.key('/');
    let fx = h.done(r, attach("c"));
    assert!(!fx.iter().any(|e| matches!(e, Effect::Attach(_))), "{fx:?}");
    assert!(matches!(h.app.mode, Mode::Filter(_)), "{:?}", h.app.mode);
    assert_eq!(
        h.app.flash.as_ref().map(|f| f.text.as_str()),
        Some("'gamma' started; Enter attaches")
    );
}

#[test]
fn without_other_machines_an_action_sent_while_another_runs_says_it_is_queued() {
    let mut h = H::new(three(), vec![]);
    assert!(!h.app.hosts_shown());
    h.select_title("alpha");
    let first = h.key('x');
    assert_eq!(runs(&first).len(), 1);
    let said = h
        .app
        .flash
        .as_ref()
        .map(|f| f.text.clone())
        .unwrap_or_default();
    assert!(!said.contains("queued"), "{said}");
    h.select_title("gamma");
    let fx = h.key('s');
    assert_eq!(runs(&fx).len(), 1, "sent at once, run after the first");
    assert_eq!(
        h.app.flash.as_ref().map(|f| f.text.as_str()),
        Some("queued behind stop alpha")
    );
    // the first one done: the next is not queued
    h.done(req_of(&first), Ok(ActionOk::default()));
    h.done(req_of(&fx), Ok(ActionOk::default()));
    h.app.flash = None;
    h.select_title("beta");
    h.key('x');
    let said = h
        .app
        .flash
        .as_ref()
        .map(|f| f.text.clone())
        .unwrap_or_default();
    assert!(!said.contains("queued"), "{said}");
}

// ----- death records, recover, scope, children, archived, signals -------------

fn death_of(s: &Session, cause: crate::core::death::Cause, summary: &str) -> DeathRecord {
    DeathRecord {
        id: 1,
        session_id: s.id.clone(),
        launch_gen: s.launch_gen,
        cause,
        exit_status: Some(1),
        exit_signal: None,
        started_at: Some(WALL0 - 10_000),
        died_at: Some(WALL0 - 5_000),
        detected_at: WALL0 - 4_000,
        uptime_ms: Some(5_000),
        fast: true,
        summary: summary.into(),
        tail: None,
        unit: None,
        server_unit: None,
    }
}

impl H {
    fn status_full(
        &mut self,
        sessions: Vec<Session>,
        deaths: HashMap<String, DeathRecord>,
        recover: RecoverSummary,
    ) -> Vec<Effect> {
        let snap = snapshot(&sessions, (WALL0 - 60_000) / 1000);
        let u = StatusUpdate {
            sessions: Some(sessions),
            groups: Some(vec![]),
            snapshot: Some(snap),
            tmux_error: None,
            error: None,
            elapsed: Duration::from_millis(2),
            deaths: Some(deaths),
            recover: Some(recover),
        };
        self.app.update(Msg::Status(Box::new(u)), self.now)
    }
}

#[test]
fn recover_key_asks_then_runs_recover() {
    let mut h = H::new(three(), vec![]);
    // nothing to recover: v only says so
    assert!(runs(&h.key('v')).is_empty());
    assert!(
        h.app
            .flash
            .as_ref()
            .unwrap()
            .text
            .contains("nothing to recover")
    );
    h.status_full(
        three(),
        HashMap::new(),
        RecoverSummary {
            count: 2,
            after_server_exit: true,
        },
    );
    assert_eq!(h.app.recover.count, 2);
    let banner = crate::tui::view::recover_banner(&h.app).unwrap();
    assert_eq!(
        banner,
        "⚠ 2 sessions were running before the last server exit — press v to recover"
    );
    h.app.flash = None;
    assert!(runs(&h.key('v')).is_empty(), "asks first");
    let Mode::Dialog(Dialog::Confirm(c)) = &h.app.mode else {
        panic!("expected a confirmation")
    };
    assert_eq!(c.kind, ConfirmKind::Recover(vec![(HostId::Local, 2)]));
    assert!(c.default_yes);
    // Esc and n decline
    for k in [KeyCode::Esc, KeyCode::Char('n')] {
        assert!(runs(&h.code(k)).is_empty(), "{k:?}");
        assert_eq!(h.app.mode, Mode::Normal, "{k:?}");
        h.key('v');
    }
    // Enter goes ahead
    let fx = h.code(KeyCode::Enter);
    assert_eq!(runs(&fx), vec![&Action::Recover { group: None }]);
    // progress lines from the worker show up in the status line
    h.app
        .update(Msg::Progress("recover: alpha Up: idle".into()), h.now);
    assert!(h.app.flash.as_ref().unwrap().text.contains("alpha"));
    // declining does nothing
    h.key('v');
    assert!(runs(&h.key('n')).is_empty());
    // after a crash (not a server exit) the banner says so
    h.status_full(
        three(),
        HashMap::new(),
        RecoverSummary {
            count: 1,
            after_server_exit: false,
        },
    );
    assert_eq!(
        crate::tui::view::recover_banner(&h.app).unwrap(),
        "⚠ 1 session was meant to be running but died — press v to recover"
    );
}

#[test]
fn without_other_machines_recover_while_one_runs_says_so_and_asks_nothing() {
    let mut h = H::new(three(), vec![]);
    assert!(!h.app.hosts_shown());
    let some = RecoverSummary {
        count: 2,
        after_server_exit: false,
    };
    h.status_full(three(), HashMap::new(), some);
    h.key('v');
    let fx = h.key('y');
    let r = req_of(&fx);
    // still counted (no new pass yet): no question, no second recover
    h.status_full(three(), HashMap::new(), some);
    let fx = h.key('v');
    assert!(runs(&fx).is_empty(), "{fx:?}");
    assert_eq!(h.app.mode, Mode::Normal);
    assert_eq!(
        h.app.flash.as_ref().map(|f| f.text.as_str()),
        Some("a recover is already running")
    );
    // done: v asks again
    h.done(r, Ok(ActionOk::default()));
    h.key('v');
    assert!(
        matches!(&h.app.mode, Mode::Dialog(Dialog::Confirm(c)) if c.kind == ConfirmKind::Recover(vec![(HostId::Local, 2)])),
        "{:?}",
        h.app.mode
    );
}

#[test]
fn group_scope_shows_one_group_and_defaults_new_sessions_to_it() {
    let now = Now {
        mono: Instant::now(),
        wall_ms: WALL0,
    };
    let mut s = settings();
    s.scope_group = Some("work".into());
    let mut h = H {
        app: App::new(s, (120, 40), now),
        now,
    };
    let sessions = vec![
        sess("a", "alpha", Some("work"), Status::Idle),
        sess("b", "beta", Some("play"), Status::Idle),
        sess("c", "gamma", None, Status::Idle),
    ];
    h.status(sessions, vec![group("work"), group("play")]);
    assert_eq!(h.titles(), vec!["#work", "alpha"]);
    assert_eq!(h.app.groups.len(), 1);
    // a new session goes into the scoped group, even from the group header
    h.key('g');
    h.key('n');
    let Mode::Dialog(Dialog::New(f)) = &h.app.mode else {
        panic!()
    };
    assert_eq!(f.group.value(), "work");
    h.code(KeyCode::Esc);
    // recover is scoped too
    h.status_full(
        vec![sess("a", "alpha", Some("work"), Status::Idle)],
        HashMap::new(),
        RecoverSummary {
            count: 1,
            after_server_exit: true,
        },
    );
    h.key('v');
    assert_eq!(
        runs(&h.key('y')),
        vec![&Action::Recover {
            group: Some("work".into())
        }]
    );
}

#[test]
fn c_creates_a_child_of_the_selected_session() {
    let mut h = H::new(
        vec![sess("p", "parent", Some("work"), Status::Idle)],
        vec![group("work")],
    );
    // on the group header there is no parent to use
    h.key('g');
    assert_eq!(h.selected(), "[work]");
    h.key('c');
    assert_eq!(h.app.mode, Mode::Normal);
    assert!(h.app.flash.as_ref().unwrap().text.contains("parent"));
    h.key('j');
    assert_eq!(h.selected(), "parent");
    h.key('c');
    let Mode::Dialog(Dialog::New(f)) = &h.app.mode else {
        panic!("expected the new dialog")
    };
    assert_eq!(f.parent, Some(("p".to_string(), "parent".to_string())));
    assert_eq!(f.group.value(), "work");
    let fx = h.code(KeyCode::Enter);
    let Action::Add(req) = runs(&fx)[0] else {
        panic!("expected an add")
    };
    assert_eq!(req.parent.as_deref(), Some("p"));
    assert_eq!(req.group.as_deref(), Some("work"));
    // `n` never sets a parent
    h.done(req_of(&fx), Ok(ActionOk::default()));
    h.key('n');
    let Mode::Dialog(Dialog::New(f)) = &h.app.mode else {
        panic!()
    };
    assert_eq!(f.parent, None);
}

#[test]
fn archived_sessions_toggle() {
    let mut all = three();
    all[2].archived_at = Some(WALL0 - 1_000);
    let mut h = H::new(all, vec![]);
    assert_eq!(h.titles(), vec!["alpha", "beta"]);
    h.key('A');
    assert!(h.app.show_archived);
    assert_eq!(h.titles(), vec!["alpha", "beta", "gamma"]);
    assert!(h.app.flash.as_ref().unwrap().text.contains("archived"));
    // counts ignore archived sessions
    assert_eq!(h.app.active_sessions().count(), 2);
    h.key('A');
    assert_eq!(h.titles(), vec!["alpha", "beta"]);
}

#[test]
fn signals_quit_and_are_remembered() {
    let mut h = H::new(three(), vec![]);
    let fx = h.app.update(Msg::Signal(15), h.now);
    assert!(fx.contains(&Effect::Quit));
    assert_eq!(h.app.exit_signal, Some(15));
}

#[test]
fn ended_sessions_preview_their_recorded_last_lines() {
    let mut s = three();
    s[2].status = Status::Error;
    s[2].launch_gen = 3;
    let d = death_of(
        &s[2],
        crate::core::death::Cause::ExitCode,
        "process exited with status 1 after 5s (fast)",
    );
    let mut h = H::new(s.clone(), vec![]);
    // without a death record an ended session is not captured
    h.key('G');
    assert_eq!(h.selected(), "gamma");
    assert!(captures(&h.advance(200)).is_empty());
    // with one, its recorded tail is fetched once
    let deaths: HashMap<String, DeathRecord> = [(s[2].id.clone(), d)].into_iter().collect();
    let mut fx = h.status_full(s.clone(), deaths.clone(), RecoverSummary::default());
    fx.extend(h.advance(200));
    let caps = captures(&fx);
    assert_eq!(caps.len(), 1);
    assert_eq!(caps[0].id, "c");
    h.app.update(
        Msg::Preview(Box::new(PreviewUpdate {
            id: "c".into(),
            result: Ok(crate::tui::ansi::parse("boom\nTraceback")),
            activity: 0,
            captured_at_ms: WALL0,
            lines: 30,
            recorded: true,
        })),
        h.now,
    );
    assert!(h.app.preview.cache[&SessionKey::local("c")].recorded);
    assert!(captures(&h.advance(2_000)).is_empty(), "fetched once");
    assert!(
        h.app
            .last_death(&HostId::Local, &h.app.sessions[2])
            .is_some()
    );
    // a death of an older launch is not "the last death"
    let mut relaunched = s[2].clone();
    relaunched.launch_gen = 4;
    assert!(h.app.last_death(&HostId::Local, &relaunched).is_none());
}

// ----- forks -------------------------------------------------------------------

/// `api` (work) can be forked: Claude with a conversation; `plain` (a
/// Claude session that never talked) cannot.
fn forkable() -> Vec<Session> {
    let mut api = sess("a", "api", Some("work"), Status::Idle);
    api.tool_session_id = Some("0a1b2c3d-1111-4222-8333-444455556666".into());
    api.tool_resumable = true;
    vec![api, sess("p", "plain", Some("work"), Status::Stopped)]
}

#[test]
fn f_forks_the_selected_session_and_selects_the_fork() {
    let mut h = H::new(forkable(), vec![group("work")]);
    h.select_title("api");
    assert!(h.app.offers(Cmd::Fork) && h.app.offers(Cmd::ForkOptions));
    let fx = h.key('f');
    assert_eq!(
        runs(&fx),
        vec![&Action::Fork(ForkRequest {
            source: "a".into(),
            title: None,
            group: None,
            start: true,
        })]
    );
    assert_eq!(h.app.mode, Mode::Normal, "no dialog");
    assert!(h.app.flash.as_ref().unwrap().text.contains("forking api"));
    // the source is not busy: forking only reads it
    assert!(h.app.pending.is_empty());
    h.done(
        req_of(&fx),
        Ok(ActionOk {
            message: Some("forked api as api-fork and started it".into()),
            select: Some("f".into()),
            ..ActionOk::default()
        }),
    );
    let mut all = forkable();
    all.push(sess("f", "api-fork", Some("work"), Status::Starting));
    h.status(all, vec![group("work")]);
    assert_eq!(h.selected(), "api-fork");
    // a fork without a conversation of its own yet cannot be forked again
    all = forkable();
    let mut pending = sess("f", "api-fork", Some("work"), Status::Starting);
    pending.fork_from = Some("0a1b2c3d-1111-4222-8333-444455556666".into());
    all.push(pending);
    h.status(all, vec![group("work")]);
    assert_eq!(h.selected(), "api-fork");
    assert!(!h.app.offers(Cmd::Fork));
    // what cannot be forked is not offered, and says why
    h.select_title("plain");
    assert!(!h.app.offers(Cmd::Fork) && !h.app.offers(Cmd::ForkOptions));
    assert!(runs(&h.key('f')).is_empty());
    assert!(
        h.app
            .flash
            .as_ref()
            .unwrap()
            .text
            .contains("'plain' has no Claude conversation to fork yet")
    );
    assert!(runs(&h.key('F')).is_empty());
    assert_eq!(h.app.mode, Mode::Normal);
    // nor on a group header
    h.key('g');
    assert_eq!(h.selected(), "[work]");
    assert!(!h.app.offers(Cmd::Fork));
    assert!(runs(&h.key('f')).is_empty());
    assert!(
        h.app
            .flash
            .as_ref()
            .unwrap()
            .text
            .contains("select the session to fork")
    );
}

#[test]
fn shift_f_opens_a_prefilled_fork_dialog() {
    let mut h = H::new(forkable(), vec![group("work")]);
    h.select_title("api");
    h.key('F');
    let Mode::Dialog(Dialog::Fork(f)) = &h.app.mode else {
        panic!("expected the fork dialog, got {:?}", h.app.mode);
    };
    assert_eq!(f.source, ("a".to_string(), "api".to_string()));
    assert_eq!(f.title.value(), "api-fork");
    assert_eq!(f.group.value(), "work");
    assert!(f.start);
    assert_eq!(f.focus, ForkField::Title);
    // as prefilled: the defaults (the core makes the name unique)
    let fx = h.code(KeyCode::Enter);
    assert_eq!(
        runs(&fx),
        vec![&Action::Fork(ForkRequest {
            source: "a".into(),
            title: None,
            group: Some(Some("work".into())),
            start: true,
        })]
    );
    // a failure stays in the dialog
    h.done(
        req_of(&fx),
        Err("a session titled 'spike' already exists in group 'work'".into()),
    );
    let Mode::Dialog(Dialog::Fork(f)) = &h.app.mode else {
        panic!()
    };
    assert_eq!(
        f.error.as_deref(),
        Some("a session titled 'spike' already exists in group 'work'")
    );
    assert!(f.busy.is_none());
    assert!(h.app.flash.is_none(), "error shown in the dialog only");
    // a typed name, no group, not started; Tab goes around the fields
    h.ctrl('u');
    h.typ("spike");
    h.code(KeyCode::Tab);
    h.ctrl('u');
    h.code(KeyCode::Tab);
    h.key(' ');
    let focus = |h: &H| match &h.app.mode {
        Mode::Dialog(Dialog::Fork(f)) => f.focus,
        m => panic!("{m:?}"),
    };
    assert_eq!(focus(&h), ForkField::Start);
    h.code(KeyCode::Tab);
    assert_eq!(focus(&h), ForkField::Title);
    h.code(KeyCode::Up);
    assert_eq!(focus(&h), ForkField::Start);
    let fx = h.code(KeyCode::Enter);
    assert_eq!(
        runs(&fx),
        vec![&Action::Fork(ForkRequest {
            source: "a".into(),
            title: Some("spike".into()),
            group: Some(None),
            start: false,
        })]
    );
    // success closes it and selects the fork once listed
    h.done(
        req_of(&fx),
        Ok(ActionOk {
            message: Some("forked api as spike".into()),
            select: Some("s".into()),
            ..ActionOk::default()
        }),
    );
    assert_eq!(h.app.mode, Mode::Normal);
    let mut all = forkable();
    all.push(sess("s", "spike", None, Status::Stopped));
    h.status(all, vec![group("work")]);
    assert_eq!(h.selected(), "spike");
    // an emptied name is the default too; pasting goes to the focused field
    h.select_title("api");
    h.key('F');
    h.ctrl('u');
    h.code(KeyCode::Tab);
    h.app.update(Msg::Paste("-two".into()), h.now);
    let fx = h.code(KeyCode::Enter);
    match runs(&fx).as_slice() {
        [Action::Fork(r)] => {
            assert_eq!(r.title, None);
            assert_eq!(r.group, Some(Some("work-two".into())));
        }
        other => panic!("{other:?}"),
    }
    // Esc closes without forking
    h.done(req_of(&fx), Ok(ActionOk::default()));
    h.key('F');
    assert!(runs(&h.code(KeyCode::Esc)).is_empty());
    assert_eq!(h.app.mode, Mode::Normal);
}

#[test]
fn fork_keys_follow_the_keymap() {
    let mut h = H::new(forkable(), vec![group("work")]);
    h.app.set_keymap(keymap(
        r#"
fork = "ctrl+f"
fork_options = ""
"#,
    ));
    assert!(h.app.flash.is_none(), "no problems");
    h.select_title("api");
    // the old keys do nothing, the new one forks
    assert!(h.key('f').is_empty());
    assert!(h.key('F').is_empty());
    assert_eq!(h.app.mode, Mode::Normal);
    match runs(&h.press("ctrl+f")).as_slice() {
        [Action::Fork(r)] => assert_eq!(r.source, "a"),
        other => panic!("{other:?}"),
    }
    // rebound on the keybinding screen: Fork with options gets 'o'
    h.keys_at(Cmd::ForkOptions);
    let fx = h.key('o');
    assert_eq!(saves(&fx), vec![vec![edit("fork_options", Some(&["o"]))]]);
    h.code(KeyCode::Esc);
    assert_eq!(h.app.mode, Mode::Normal);
    h.key('o');
    assert!(matches!(h.app.mode, Mode::Dialog(Dialog::Fork(_))));
}

// ----- the notification screen -------------------------------------------------

fn notify_saves(fx: &[Effect]) -> Vec<Vec<TableEdit>> {
    fx.iter()
        .filter_map(|e| match e {
            Effect::SaveNotify(v) => Some(v.clone()),
            _ => None,
        })
        .collect()
}

fn played(fx: &[Effect]) -> Vec<String> {
    fx.iter()
        .filter_map(|e| match e {
            Effect::PlaySound(s) => Some(s.clone()),
            _ => None,
        })
        .collect()
}

fn stopped(fx: &[Effect]) -> bool {
    fx.contains(&Effect::StopSound)
}

impl H {
    fn notify_view(&self) -> NotifyView {
        match &self.app.mode {
            Mode::Notify(v) => v.clone(),
            m => panic!("not on the notification screen: {m:?}"),
        }
    }

    /// Open the notification screen with `row` selected.
    fn notify_at(&mut self, row: NotifyRow) {
        if !matches!(self.app.mode, Mode::Notify(_)) {
            self.key('N');
        }
        self.code(KeyCode::Home);
        let i = NotifyRow::ALL.iter().position(|r| *r == row).unwrap();
        for _ in 0..i {
            self.key('j');
        }
        assert_eq!(self.notify_view().row(), row);
    }

    fn notify_notice(&self) -> String {
        self.notify_view().notice.map(|n| n.0).unwrap_or_default()
    }
}

fn str_edit(k: &str, v: &str) -> TableEdit {
    (k.into(), Some(TableValue::Str(v.into())))
}

#[test]
fn the_notification_screen_opens_moves_and_closes() {
    let mut h = H::new(three(), vec![]);
    assert!(h.key('N').is_empty());
    assert_eq!(h.notify_view(), NotifyView::default());
    // its own navigation: the list's selection stays
    h.key('j');
    h.code(KeyCode::Down);
    assert_eq!(h.notify_view().selected, 2);
    assert_eq!(h.selected(), "alpha");
    h.key('G');
    assert_eq!(h.notify_view().row(), NotifyRow::WhenAttached);
    h.key('j');
    assert_eq!(h.notify_view().row(), NotifyRow::WhenAttached);
    h.key('k');
    h.key('g');
    assert_eq!(h.notify_view().selected, 0);
    for close in ["esc", "q", "N"] {
        if !matches!(h.app.mode, Mode::Notify(_)) {
            h.key('N');
        }
        // closing stops a sound still playing
        assert_eq!(h.press(close), [Effect::StopSound], "{close}");
        assert_eq!(h.app.mode, Mode::Normal, "{close}");
    }
    assert!(h.app.pending.is_empty());
}

#[test]
fn picking_a_sound_plays_it_and_saves_it() {
    let mut h = H::new(three(), vec![]);
    h.notify_at(NotifyRow::Sound);
    // none → bell → complete → message → none
    let fx = h.code(KeyCode::Right);
    assert_eq!(played(&fx), ["bell"]);
    assert_eq!(notify_saves(&fx), vec![vec![str_edit("sound", "bell")]]);
    assert_eq!(h.app.notify.sound, "bell");
    h.key('l');
    let fx = h.key('l');
    assert_eq!(played(&fx), ["message"]);
    assert!(!stopped(&fx), "a new sound stops the old one itself");
    let fx = h.key('l');
    assert_eq!(h.app.notify.sound, "");
    assert!(played(&fx).is_empty(), "none plays nothing");
    assert!(stopped(&fx), "none stops the sound still playing");
    let fx = h.key('h');
    assert_eq!(played(&fx), ["message"]);
    // Enter plays what is set
    let fx = h.code(KeyCode::Enter);
    assert_eq!(played(&fx), ["message"]);
    assert!(notify_saves(&fx).is_empty());
    assert_eq!(h.notify_notice(), "playing message");
    // and on none, Enter is silence too
    h.key('l');
    let fx = h.code(KeyCode::Enter);
    assert!(played(&fx).is_empty() && stopped(&fx));
}

#[test]
fn the_input_sound_can_follow_the_done_sound() {
    let mut h = H::new(three(), vec![]);
    h.app.notify.sound = "complete".into();
    h.notify_at(NotifyRow::InputSound);
    assert_eq!(
        crate::tui::view::notify_value_text(&h.app, NotifyRow::InputSound),
        "same as done"
    );
    // Enter: the done sound, which it follows
    assert_eq!(played(&h.code(KeyCode::Enter)), ["complete"]);
    // → none: silent, and saved as ""
    let fx = h.key('l');
    assert_eq!(h.app.notify.input_sound, Some(String::new()));
    assert!(played(&fx).is_empty());
    assert!(stopped(&fx));
    assert_eq!(notify_saves(&fx), vec![vec![str_edit("input_sound", "")]]);
    let fx = h.key('l');
    assert_eq!(played(&fx), ["bell"]);
    // ← ← back to following: the entry is removed
    h.key('h');
    let fx = h.key('h');
    assert_eq!(h.app.notify.input_sound, None);
    assert_eq!(notify_saves(&fx), vec![vec![("input_sound".into(), None)]]);
    assert_eq!(played(&fx), ["complete"]);
}

#[test]
fn a_sound_file_from_the_config_stays_a_choice() {
    let mut s = settings();
    s.notify.sound = "~/ding.wav".into();
    let mut h = H::new(three(), vec![]);
    h.app.settings = s.clone();
    h.app.notify = s.notify;
    assert_eq!(
        h.app.notify_sound_choices(NotifyRow::Sound),
        [
            Some(String::new()),
            Some("~/ding.wav".into()),
            Some("bell".into()),
            Some("complete".into()),
            Some("message".into()),
        ]
    );
    h.notify_at(NotifyRow::Sound);
    h.key('l');
    assert_eq!(h.app.notify.sound, "bell");
    h.key('h');
    assert_eq!(h.app.notify.sound, "~/ding.wav");
}

#[test]
fn toggles_and_the_timeout_are_saved_with_what_is_not_saved_yet() {
    let mut h = H::new(three(), vec![]);
    h.notify_at(NotifyRow::Desktop);
    let fx = h.code(KeyCode::Enter);
    assert!(h.app.notify.desktop);
    assert_eq!(
        notify_saves(&fx),
        vec![vec![("desktop".into(), Some(TableValue::Bool(true)))]]
    );
    // not answered yet: the next save carries both
    h.key('j');
    let fx = h.key('l');
    assert_eq!(h.app.notify.timeout_ms, 6_000);
    let edits = notify_saves(&fx).pop().unwrap();
    assert_eq!(
        edits,
        vec![
            ("desktop".into(), Some(TableValue::Bool(true))),
            ("timeout_ms".into(), Some(TableValue::Int(6_000))),
        ]
    );
    h.app.update(
        Msg::NotifySaved {
            edits,
            result: Ok("~/.config/agent-swarm/config.toml".into()),
        },
        h.now,
    );
    assert!(
        h.notify_notice()
            .ends_with("saved to ~/.config/agent-swarm/config.toml")
    );
    // saved: the next change carries only itself
    h.notify_at(NotifyRow::OnDone);
    let fx = h.code(KeyCode::Char(' '));
    assert_eq!(
        h.app.notify.events,
        [NotifyEvent::Input, NotifyEvent::Error]
    );
    assert_eq!(
        notify_saves(&fx),
        vec![vec![(
            "events".into(),
            Some(TableValue::List(vec!["input".into(), "error".into()]))
        )]]
    );
    // back on: in the canonical order
    h.key('l');
    assert_eq!(h.app.notify.events, NotifyEvent::ALL);
    // a failed save is shown and retried with the next change
    let fx = h.key('l');
    let edits = notify_saves(&fx).pop().unwrap();
    h.app.update(
        Msg::NotifySaved {
            edits,
            result: Err("read-only file system".into()),
        },
        h.now,
    );
    assert_eq!(
        h.notify_notice(),
        "[notify] not saved: read-only file system"
    );
    h.notify_at(NotifyRow::WhenAttached);
    let fx = h.key('l');
    let keys: Vec<String> = notify_saves(&fx)
        .pop()
        .unwrap()
        .into_iter()
        .map(|(k, _)| k)
        .collect();
    assert_eq!(keys, ["events", "when_attached"]);
}

#[test]
fn the_volume_steps_to_the_ends_plays_and_saves() {
    let mut h = H::new(three(), vec![]);
    h.notify_at(NotifyRow::Volume);
    assert_eq!(h.app.notify.volume, 100);
    // no sound set: nothing to hear, the level is saved all the same
    let fx = h.key('h');
    assert_eq!(h.app.notify.volume, 90);
    assert!(played(&fx).is_empty());
    assert_eq!(h.notify_notice(), "Volume: 90% (no sound set)");
    assert_eq!(
        notify_saves(&fx),
        vec![vec![("volume".into(), Some(TableValue::Int(90)))]]
    );
    // the done sound plays at the new level, else the input sound
    h.app.notify.input_sound = Some("bell".into());
    assert_eq!(played(&h.key('h')), ["bell"]);
    h.app.notify.sound = "complete".into();
    let fx = h.key('h');
    assert_eq!(h.app.notify.volume, 70);
    assert_eq!(played(&fx), ["complete"]);
    assert_eq!(h.notify_notice(), "Volume: 70%");
    assert_eq!(played(&h.code(KeyCode::Enter)), ["complete"]);
    // never round: 10 % stays 10 %, 100 % stays 100 %
    for _ in 0..12 {
        h.key('h');
    }
    assert_eq!(h.app.notify.volume, 10);
    for _ in 0..12 {
        h.key('l');
    }
    assert_eq!(h.app.notify.volume, 100);
    // a configured odd value is a stop until left
    h.app.notify.volume = 35;
    assert!(h.app.notify_volumes().contains(&35));
    h.key('l');
    assert_eq!(h.app.notify.volume, 40);
    h.key('h');
    assert_eq!(h.app.notify.volume, 30);
}

#[test]
fn the_timeout_wraps_and_keeps_a_configured_odd_value() {
    let mut h = H::new(three(), vec![]);
    h.app.notify.timeout_ms = 7_500;
    assert!(h.app.notify_timeouts().contains(&7_500));
    h.notify_at(NotifyRow::Timeout);
    h.key('l');
    assert_eq!(h.app.notify.timeout_ms, 8_000);
    // once left, the odd value is no stop any more
    h.key('h');
    assert_eq!(h.app.notify.timeout_ms, 6_000);
    h.app.notify.timeout_ms = 1_000;
    h.key('h');
    assert_eq!(h.app.notify.timeout_ms, 60_000);
}

#[test]
fn a_test_notification_needs_something_to_show() {
    let mut h = H::new(three(), vec![]);
    h.notify_at(NotifyRow::OnError);
    assert!(h.key('t').is_empty());
    assert!(h.notify_notice().starts_with("nothing to show for error"));
    h.app.notify.desktop = true;
    assert_eq!(h.key('t'), vec![Effect::TestNotify(NotifyEvent::Error)]);
    // the runtime reports what could not start
    h.app.update(
        Msg::NotifyTried {
            what: "test error".into(),
            problems: vec!["notify-send not found".into()],
        },
        h.now,
    );
    assert_eq!(h.notify_notice(), "test error: notify-send not found");
    let n = h.notify_view().notice.unwrap();
    assert_eq!(n.1, Level::Error);
    // outside the screen: a flash
    h.press("esc");
    h.app.update(
        Msg::NotifyTried {
            what: "playing bell".into(),
            problems: vec!["no sound player found".into()],
        },
        h.now,
    );
    assert_eq!(
        h.app.flash.as_ref().map(|f| f.text.as_str()),
        Some("playing bell: no sound player found")
    );
}

// ----- several machines ----------------------------------------------------------

fn nug() -> HostId {
    HostId::remote("nugget")
}

impl H {
    /// A status pass of machine `host` (another one than this).
    fn host_status(
        &mut self,
        host: &str,
        sessions: Vec<Session>,
        groups: Vec<Group>,
    ) -> Vec<Effect> {
        let snap = snapshot(&sessions, (WALL0 - 60_000) / 1000);
        let u = StatusUpdate {
            sessions: Some(sessions),
            groups: Some(groups),
            snapshot: Some(snap),
            elapsed: Duration::from_millis(3),
            ..StatusUpdate::default()
        };
        self.app
            .update(Msg::status(HostId::remote(host), u), self.now)
    }

    /// Select the row `pick` finds.
    fn select_row(&mut self, pick: impl Fn(&Row) -> bool) {
        let i = self.app.rows.iter().position(pick).expect("no such row");
        self.app.selected = i;
        self.app.update(Msg::Tick, self.now);
    }
}

fn requests(fx: &[Effect]) -> Vec<&ActionRequest> {
    fx.iter()
        .filter_map(|e| match e {
            Effect::Run(r) => Some(r),
            _ => None,
        })
        .collect()
}

#[test]
fn machine_rows_only_once_another_machine_is_known() {
    let mut h = H::new(three(), vec![]);
    assert!(!h.app.hosts_shown());
    assert_eq!(h.titles(), vec!["alpha", "beta", "gamma"]);
    // this machine's name, an empty one: refused, nothing changes
    for bad in ["", "local", "LOCAL", "Local"] {
        assert!(!h.app.add_host(bad), "{bad:?}");
    }
    assert_eq!(h.titles(), vec!["alpha", "beta", "gamma"]);
    assert!(h.app.add_host("nugget"));
    assert!(!h.app.add_host("nugget"), "known already");
    assert!(h.app.hosts_shown());
    // never loaded: its row only
    assert_eq!(
        h.titles(),
        vec!["@local", "alpha", "beta", "gamma", "@nugget"]
    );
    assert_eq!(h.selected(), "alpha");
    // removing it gives the list as it was
    assert!(!h.app.remove_host(&HostId::Local), "this machine stays");
    assert!(!h.app.remove_host(&HostId::remote("ghost")));
    assert!(h.app.remove_host(&nug()));
    assert!(!h.app.remove_host(&nug()));
    assert_eq!(h.titles(), vec!["alpha", "beta", "gamma"]);
    assert_eq!(h.selected(), "alpha");
}

#[test]
fn machines_are_listed_in_order_with_their_own_sessions() {
    let mut h = H::new(three(), vec![]);
    assert!(h.app.add_host("zeta"));
    assert!(h.app.add_host("nugget"));
    // the same id as this machine's alpha
    h.host_status(
        "nugget",
        vec![
            sess("a", "getaway", Some("herald"), Status::Running),
            sess("x", "shell", Some("herald"), Status::Waiting),
        ],
        vec![group("herald")],
    );
    assert_eq!(
        h.titles(),
        vec![
            "@local", "alpha", "beta", "gamma", "@nugget", "#herald", "getaway", "shell", "@zeta"
        ]
    );
    let Some(Row::Host {
        host,
        total,
        counts,
        collapsed,
    }) = h.app.rows.get(4)
    else {
        panic!("machine row expected: {:?}", h.app.rows.get(4))
    };
    assert_eq!((host, *total, *collapsed), (&nug(), 2, false));
    assert_eq!(counts[rows::status_index(Status::Waiting)], 1);
    assert_eq!(counts[rows::status_index(Status::Running)], 1);
    // a machine with no sessions: its row, nothing counted
    assert!(matches!(
        h.app.rows.last(),
        Some(Row::Host { total: 0, .. })
    ));
    // two sessions with one id, kept apart
    let local_a = h.app.session(&SessionKey::local("a")).unwrap();
    assert_eq!(local_a.title, "alpha");
    let nug_a = h.app.session(&SessionKey::new(nug(), "a")).unwrap();
    assert_eq!(nug_a.title, "getaway");
    // counted across machines; this machine's own list as before
    assert_eq!(h.app.listed_sessions().count(), 5);
    assert_eq!(h.app.active_sessions().count(), 5);
    assert_eq!(h.app.sessions.len(), 3);
    // the next waiting session is on the other machine
    assert!(h.app.offers(Cmd::NextWaiting));
    h.key('w');
    assert_eq!(h.selected(), "shell");
}

#[test]
fn a_status_of_an_unknown_machine_changes_nothing() {
    let mut h = H::new(three(), vec![]);
    let fx = h.host_status(
        "ghost",
        vec![sess("g", "ghost", None, Status::Waiting)],
        vec![],
    );
    assert!(fx.is_empty(), "{fx:?}");
    assert_eq!(h.titles(), vec!["alpha", "beta", "gamma"]);
    assert!(h.app.world(&HostId::remote("ghost")).is_none());
    // also not once another machine is known
    h.app.add_host("nugget");
    h.host_status(
        "ghost",
        vec![sess("g", "ghost", None, Status::Waiting)],
        vec![],
    );
    assert_eq!(
        h.titles(),
        vec!["@local", "alpha", "beta", "gamma", "@nugget"]
    );
    // the local `-g` scope is no view of another machine
    let mut settings = settings();
    settings.scope_group = Some("work".into());
    let now = h.now;
    let mut h = H {
        app: App::new(settings, (120, 40), now),
        now,
    };
    h.status(
        vec![
            sess("a", "alpha", Some("work"), Status::Idle),
            sess("b", "beta", Some("play"), Status::Idle),
        ],
        vec![group("work"), group("play")],
    );
    h.app.add_host("nugget");
    h.host_status(
        "nugget",
        vec![sess("n", "one", Some("play"), Status::Idle)],
        vec![group("play")],
    );
    assert_eq!(
        h.titles(),
        vec!["@local", "#work", "alpha", "@nugget", "#play", "one"]
    );
}

#[test]
fn the_same_session_id_on_two_machines_is_busy_on_its_own() {
    let mut h = H::new(three(), vec![]);
    h.app.add_host("nugget");
    h.host_status(
        "nugget",
        vec![sess("a", "getaway", None, Status::Running)],
        vec![],
    );
    h.select_title("getaway");
    let fx = h.key('x');
    let reqs = requests(&fx);
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].host, nug());
    assert_eq!(reqs[0].action, Action::Stop("a".into()));
    let remote_req = reqs[0].req;
    assert_eq!(
        h.app.pending_of(&nug(), "a").map(String::as_str),
        Some("stopping")
    );
    assert!(h.app.pending.is_empty(), "this machine's a is not busy");
    assert!(!h.app.offers(Cmd::Stop), "busy");
    // a second stop is refused while the first runs
    assert!(runs(&h.key('x')).is_empty());
    assert!(
        h.app
            .flash
            .as_ref()
            .unwrap()
            .text
            .contains("getaway is busy")
    );
    // this machine's a is not: its own stop runs, on this machine
    h.select_title("alpha");
    assert!(h.app.offers(Cmd::Stop));
    let fx = h.key('x');
    let reqs = requests(&fx);
    assert_eq!(reqs.len(), 1);
    assert_eq!(
        (&reqs[0].host, &reqs[0].action),
        (&HostId::Local, &Action::Stop("a".into()))
    );
    let local_req = reqs[0].req;
    assert_eq!(h.app.pending.get("a").map(String::as_str), Some("stopping"));
    // the other machine's outcome frees only its session
    h.done(remote_req, Err("not supported yet".into()));
    assert!(h.app.pending_of(&nug(), "a").is_none());
    assert_eq!(h.app.pending.get("a").map(String::as_str), Some("stopping"));
    assert!(
        h.app
            .flash
            .as_ref()
            .unwrap()
            .text
            .contains("stop getaway failed"),
        "{:?}",
        h.app.flash
    );
    h.done(local_req, Ok(ActionOk::default()));
    assert!(h.app.pending.is_empty());
}

#[test]
fn the_selection_survives_updates_of_another_machine() {
    let mut h = H::new(three(), vec![]);
    h.app.add_host("nugget");
    h.host_status(
        "nugget",
        vec![sess("n1", "one", None, Status::Idle)],
        vec![],
    );
    h.select_title("one");
    // this machine's list grows above it: the selection follows
    let mut more = three();
    more.insert(0, sess("z", "aaa-new", None, Status::Idle));
    h.status(more, vec![]);
    assert_eq!(h.selected(), "one");
    // a machine listed before it appears
    assert!(h.app.add_host("box"));
    assert_eq!(h.selected(), "one");
    // its own machine's update with a session before it
    h.host_status(
        "nugget",
        vec![
            sess("n0", "zero", None, Status::Idle),
            sess("n1", "one", None, Status::Idle),
        ],
        vec![],
    );
    assert_eq!(h.selected(), "one");
    // a session of this machine stays selected while another one changes
    h.select_title("beta");
    h.host_status("nugget", vec![], vec![]);
    assert_eq!(h.selected(), "beta");
    h.host_status("box", vec![sess("b1", "boxed", None, Status::Idle)], vec![]);
    assert_eq!(h.selected(), "beta");
    // the selected session gone with its machine's pass: a row of its
    // machine takes its place, not the next machine's (Enter there could
    // connect it)
    h.select_title("boxed");
    h.host_status("box", vec![], vec![]);
    assert_eq!(h.selected(), "@box");
}

#[test]
fn the_first_pass_of_any_machine_selects_the_first_session() {
    let now = Now {
        mono: Instant::now(),
        wall_ms: WALL0,
    };
    let mut h = H {
        app: App::new(settings(), (120, 40), now),
        now,
    };
    h.app.add_host("nugget");
    assert_eq!(h.titles(), vec!["@local", "@nugget"]);
    h.host_status(
        "nugget",
        vec![sess("n1", "one", None, Status::Idle)],
        vec![],
    );
    assert_eq!(h.selected(), "one");
    // this machine's first pass keeps it
    h.status(three(), vec![]);
    assert_eq!(h.selected(), "one");
    assert!(h.app.loaded);
}

#[test]
fn machine_rows_fold_with_the_group_keys_in_memory() {
    let mut h = H::new(
        vec![sess("a", "alpha", Some("work"), Status::Idle)],
        vec![group("work")],
    );
    h.app.add_host("nugget");
    let mut herald = group("herald");
    herald.collapsed = true; // that machine's own flag: not this view's
    h.host_status(
        "nugget",
        vec![
            sess("n1", "one", Some("herald"), Status::Idle),
            sess("n2", "two", None, Status::Idle),
        ],
        vec![herald],
    );
    let all = vec![
        "@local", "#work", "alpha", "@nugget", "#~", "two", "#herald", "one",
    ];
    assert_eq!(h.titles(), all);
    h.select_title("@nugget");
    assert!(h.app.offers(Cmd::Collapse) && !h.app.offers(Cmd::Expand));
    assert!(!h.app.offers(Cmd::Delete) && h.app.offers(Cmd::Rename));
    let fx = h.key('h');
    assert!(runs(&fx).is_empty(), "kept in memory: {fx:?}");
    assert_eq!(h.titles(), vec!["@local", "#work", "alpha", "@nugget+"]);
    assert_eq!(h.selected(), "@nugget");
    assert!(runs(&h.key('h')).is_empty());
    assert!(h.app.offers(Cmd::Expand));
    // folded across that machine's passes
    h.host_status(
        "nugget",
        vec![sess("n1", "one", Some("herald"), Status::Idle)],
        vec![group("herald")],
    );
    assert_eq!(h.titles(), vec!["@local", "#work", "alpha", "@nugget+"]);
    h.key('l');
    assert_eq!(
        h.titles(),
        vec!["@local", "#work", "alpha", "@nugget", "#herald", "one"]
    );
    h.key(' ');
    assert_eq!(h.titles(), vec!["@local", "#work", "alpha", "@nugget+"]);
    assert!(runs(&h.code(KeyCode::Enter)).is_empty());
    assert_eq!(h.selected(), "@nugget");
    assert_eq!(h.titles().len(), 6);
    // another machine's group folds in memory, this machine's is saved
    h.select_title("one");
    assert!(runs(&h.key('h')).is_empty());
    assert_eq!(
        h.titles(),
        vec!["@local", "#work", "alpha", "@nugget", "+herald"]
    );
    h.select_title("alpha");
    let fx = h.key('h');
    let reqs = requests(&fx);
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].host, HostId::Local);
    assert_eq!(
        reqs[0].action,
        Action::SetCollapsed {
            group: "work".into(),
            collapsed: true
        }
    );
    // a machine row folds this machine too; its groups keep their state
    h.select_title("@local");
    assert!(runs(&h.key('h')).is_empty());
    assert_eq!(h.titles(), vec!["@local+", "@nugget", "+herald"]);
    h.key('l');
    assert_eq!(h.titles(), vec!["@local", "+work", "@nugget", "+herald"]);
    // the fold of a machine row is nothing while a filter is active
    h.select_title("@nugget");
    h.key('h');
    h.code(KeyCode::Tab); // status filter: waiting (none)
    h.code(KeyCode::BackTab);
    h.key('/');
    h.typ("one");
    h.code(KeyCode::Enter);
    assert_eq!(h.titles(), vec!["@nugget", "#herald", "one"]);
    h.select_title("@nugget");
    assert!(!h.app.offers(Cmd::Collapse));
    h.key('h');
    assert!(h.app.flash.as_ref().unwrap().text.contains("stay expanded"));
    h.code(KeyCode::Esc);
    assert_eq!(h.titles(), vec!["@local", "+work", "@nugget+"]);
}

#[test]
fn a_session_without_a_group_header_folds_its_machine() {
    let mut h = H::new(three(), vec![]);
    h.app.add_host("nugget");
    h.host_status(
        "nugget",
        vec![sess("n1", "one", None, Status::Idle)],
        vec![],
    );
    h.select_title("one");
    assert!(h.app.offers(Cmd::Collapse));
    assert!(runs(&h.key('h')).is_empty());
    assert_eq!(
        h.titles(),
        vec!["@local", "alpha", "beta", "gamma", "@nugget+"]
    );
    assert_eq!(h.selected(), "@nugget");
    // with only this machine there is nothing to fold (as before)
    let mut h = H::new(three(), vec![]);
    assert!(!h.app.offers(Cmd::Collapse));
    assert!(runs(&h.key('h')).is_empty());
    assert_eq!(h.titles(), vec!["alpha", "beta", "gamma"]);
}

#[test]
fn filters_work_across_machines() {
    let mut h = H::new(vec![sess("a", "alpha", None, Status::Idle)], vec![]);
    h.app.add_host("nugget");
    h.host_status(
        "nugget",
        vec![
            sess("n1", "needs-me", Some("herald"), Status::Waiting),
            sess("n2", "quiet", Some("herald"), Status::Idle),
        ],
        vec![group("herald")],
    );
    h.code(KeyCode::Tab); // waiting
    assert_eq!(h.titles(), vec!["@nugget", "#herald", "needs-me"]);
    h.code(KeyCode::Tab); // running: nothing anywhere
    assert!(h.app.rows.is_empty());
    h.code(KeyCode::Tab); // idle: on both machines
    assert_eq!(
        h.titles(),
        vec!["@local", "alpha", "@nugget", "#herald", "quiet"]
    );
    h.code(KeyCode::Esc);
    h.key('/');
    h.typ("quiet");
    assert_eq!(h.titles(), vec!["@nugget", "#herald", "quiet"]);
    assert_eq!(h.selected(), "quiet");
    // fuzzy only when no machine has a substring match ("nme": needs-me)
    h.code(KeyCode::Esc);
    h.key('/');
    h.typ("nme");
    assert_eq!(h.titles(), vec!["@nugget", "#herald", "needs-me"]);
    h.code(KeyCode::Esc);
    assert_eq!(h.titles().len(), 6);
}

#[test]
fn next_waiting_unfolds_another_machine_and_its_group() {
    let mut h = H::new(vec![sess("a", "alpha", None, Status::Idle)], vec![]);
    h.app.add_host("nugget");
    h.host_status(
        "nugget",
        vec![
            sess("n1", "needs-me", Some("herald"), Status::Waiting),
            sess("n2", "quiet", None, Status::Idle),
        ],
        vec![group("herald")],
    );
    h.select_title("needs-me");
    h.key('h'); // collapse herald (in memory)
    h.select_title("@nugget");
    h.key('h'); // fold the machine
    assert_eq!(h.titles(), vec!["@local", "alpha", "@nugget+"]);
    h.select_title("alpha");
    assert!(h.app.offers(Cmd::NextWaiting));
    let fx = h.key('w');
    assert!(runs(&fx).is_empty(), "nothing saved for another machine");
    assert_eq!(h.selected(), "needs-me");
    assert_eq!(
        h.titles(),
        vec![
            "@local", "alpha", "@nugget", "#~", "quiet", "#herald", "needs-me"
        ]
    );
    // nothing waiting anywhere
    h.host_status(
        "nugget",
        vec![sess("n2", "quiet", None, Status::Idle)],
        vec![],
    );
    assert!(!h.app.offers(Cmd::NextWaiting));
    h.key('w');
    assert!(
        h.app
            .flash
            .as_ref()
            .unwrap()
            .text
            .contains("no session is waiting")
    );
}

#[test]
fn attach_preview_and_actions_carry_the_machine_to_the_workers() {
    let mut h = H::new(three(), vec![]);
    h.app.add_host("nugget");
    h.host_status(
        "nugget",
        vec![sess("a", "getaway", None, Status::Running)],
        vec![],
    );
    h.select_title("getaway");
    // a live pane there: attach, to that machine's session a
    let fx = h.code(KeyCode::Enter);
    assert_eq!(fx, vec![Effect::Attach(SessionKey::new(nug(), "a"))]);
    // the preview captures that machine's pane
    let fx = h.advance(200);
    let caps = captures(&fx);
    assert_eq!(caps.len(), 1, "{fx:?}");
    assert_eq!(
        (
            &caps[0].host,
            caps[0].id.as_str(),
            caps[0].tmux_session.as_str()
        ),
        (&nug(), "a", "as-a")
    );
    let failed = PreviewError::Failed("not supported yet".into());
    h.app.update(
        Msg::preview(
            nug(),
            PreviewUpdate {
                id: "a".into(),
                result: Err(failed.clone()),
                activity: caps[0].activity,
                captured_at_ms: h.now.wall_ms,
                lines: caps[0].lines,
                recorded: false,
            },
        ),
        h.now,
    );
    let key = SessionKey::new(nug(), "a");
    assert_eq!(h.app.preview.cache[&key].error, Some(failed));
    assert!(!h.app.preview.cache.contains_key(&SessionKey::local("a")));
    assert_eq!(h.app.preview.target_key(), Some(key.clone()));
    assert!(h.app.preview.in_flight.is_empty());
    // the attach's end, for that machine's session
    let fx = h.app.update(
        Msg::attach_done(key.clone(), Err("not supported yet".into())),
        h.now,
    );
    assert!(fx.contains(&Effect::RefreshStatus));
    assert!(
        h.app
            .flash
            .as_ref()
            .unwrap()
            .text
            .contains("attach getaway failed"),
        "{:?}",
        h.app.flash
    );
    assert!(!h.app.preview.cache.contains_key(&key));
    // delete asks, then runs there
    h.key('d');
    let Mode::Dialog(Dialog::Confirm(c)) = &h.app.mode else {
        panic!("confirm expected")
    };
    assert_eq!(c.kind, ConfirmKind::Delete(key.clone()));
    let fx = h.key('y');
    let reqs = requests(&fx);
    assert_eq!(reqs.len(), 1);
    assert_eq!(
        (&reqs[0].host, &reqs[0].action),
        (&nug(), &Action::Delete("a".into()))
    );
}

#[test]
fn start_and_attach_on_another_machine_attaches_there() {
    let mut h = H::new(three(), vec![]);
    h.app.add_host("nugget");
    h.host_status(
        "nugget",
        vec![sess("c", "cold", None, Status::Stopped)],
        vec![],
    );
    h.select_title("cold");
    h.code(KeyCode::Enter);
    let Mode::Dialog(Dialog::Confirm(c)) = &h.app.mode else {
        panic!("confirm expected")
    };
    assert_eq!(
        c.kind,
        ConfirmKind::StartAttach(SessionKey::new(nug(), "c"))
    );
    let fx = h.key('y');
    let reqs = requests(&fx);
    assert_eq!(
        (&reqs[0].host, &reqs[0].action),
        (&nug(), &Action::StartThenAttach("c".into()))
    );
    let fx = h.done(
        req_of(&fx),
        Ok(ActionOk {
            attach: Some("c".into()),
            select: Some("c".into()),
            ..ActionOk::default()
        }),
    );
    // this machine's gamma is "c" too: the attach is the other machine's
    assert!(fx.contains(&Effect::Attach(SessionKey::new(nug(), "c"))));
    assert!(!fx.contains(&Effect::Attach(SessionKey::local("c"))));
}

#[test]
fn dialogs_act_on_the_machine_of_the_selected_row() {
    let mut h = H::new(
        vec![sess("a", "alpha", Some("work"), Status::Idle)],
        vec![group("work")],
    );
    h.app.add_host("nugget");
    h.host_status(
        "nugget",
        vec![sess("n", "one", Some("work"), Status::Running)],
        vec![group("work")],
    );
    // rename the other machine's group "work": this machine's stays
    h.select_row(|r| matches!(r, Row::Group { host, .. } if *host == nug()));
    h.key('R');
    let Mode::Dialog(Dialog::RenameGroup(p)) = &h.app.mode else {
        panic!("rename expected")
    };
    assert_eq!(p.host, nug());
    h.code(KeyCode::End);
    h.typ("2");
    let fx = h.code(KeyCode::Enter);
    let reqs = requests(&fx);
    assert_eq!(
        (&reqs[0].host, &reqs[0].action),
        (
            &nug(),
            &Action::RenameGroup {
                from: Some("work".into()),
                to: "work2".into()
            }
        )
    );
    h.done(req_of(&fx), Ok(ActionOk::default()));
    assert_eq!(
        h.titles(),
        vec!["@local", "#work", "alpha", "@nugget", "#work2", "one"]
    );
    assert_eq!(h.app.groups[0].name, "work", "this machine's group");
    // move, rename, fork, new: all for that machine
    h.select_title("one");
    h.key('m');
    let Mode::Dialog(Dialog::Move(p)) = &h.app.mode else {
        panic!("move expected")
    };
    assert_eq!((&p.host, p.id.as_str()), (&nug(), "n"));
    // completion offers that machine's groups only
    h.code(KeyCode::Tab);
    let Mode::Dialog(Dialog::Move(p)) = &h.app.mode else {
        panic!("move expected")
    };
    assert_eq!(p.input.value(), "work2");
    let fx = h.code(KeyCode::Enter);
    assert_eq!(requests(&fx)[0].host, nug());
    h.done(req_of(&fx), Ok(ActionOk::default()));
    let fx = h.key('f');
    assert_eq!(requests(&fx).len(), 0, "a shell cannot be forked");
    h.key('n');
    let Mode::Dialog(Dialog::New(f)) = &h.app.mode else {
        panic!("new expected")
    };
    assert_eq!(f.host, nug());
    // (its group was renamed there: the TUI's copy followed)
    assert_eq!(f.group.value(), "work2");
    let fx = h.code(KeyCode::Enter);
    assert_eq!(requests(&fx)[0].host, nug());
    // the group delete of the other machine: confirmed for it
    h.done(req_of(&fx), Err("not supported yet".into()));
    h.code(KeyCode::Esc);
    h.select_row(|r| matches!(r, Row::Group { host, .. } if *host == nug()));
    h.key('d');
    let Mode::Dialog(Dialog::Confirm(c)) = &h.app.mode else {
        panic!("confirm expected")
    };
    assert_eq!(c.kind, ConfirmKind::DeleteGroup(nug(), "work2".into()));
    // a machine row: nothing to delete; rename is the machine's name here
    h.code(KeyCode::Esc);
    h.select_title("@nugget");
    h.key('d');
    assert_eq!(h.app.mode, Mode::Normal);
    h.key('R');
    let Mode::Dialog(Dialog::RenameMachine(p)) = &h.app.mode else {
        panic!("rename machine expected")
    };
    assert_eq!((&p.host, p.id.as_str()), (&nug(), "nugget"));
    h.code(KeyCode::Esc);
    assert_eq!(h.app.mode, Mode::Normal);
    // new on a machine row: for that machine, without this machine's cwd
    h.key('n');
    let Mode::Dialog(Dialog::New(f)) = &h.app.mode else {
        panic!("new expected")
    };
    assert_eq!((&f.host, f.path.value()), (&nug(), ""));
}

#[test]
fn a_removed_machine_takes_its_state_along() {
    let mut h = H::new(three(), vec![]);
    h.app.add_host("nugget");
    h.host_status(
        "nugget",
        vec![sess("n", "one", None, Status::Stopped)],
        vec![],
    );
    h.select_title("one");
    h.code(KeyCode::Enter);
    let fx = h.key('y');
    let req = req_of(&fx);
    assert!(h.app.pending_of(&nug(), "n").is_some());
    assert!(h.app.remove_host(&nug()));
    assert!(h.app.pending_of(&nug(), "n").is_none());
    assert_eq!(h.titles(), vec!["alpha", "beta", "gamma"]);
    assert_eq!(h.selected(), "gamma", "clamped");
    // its late outcome selects and attaches nothing
    let fx = h.done(
        req,
        Ok(ActionOk {
            attach: Some("n".into()),
            select: Some("n".into()),
            ..ActionOk::default()
        }),
    );
    assert!(!fx.iter().any(|e| matches!(e, Effect::Attach(_))), "{fx:?}");
    // and its late pass, capture or attach end changes nothing
    h.host_status(
        "nugget",
        vec![sess("n", "one", None, Status::Waiting)],
        vec![],
    );
    h.app.update(
        Msg::preview(
            nug(),
            PreviewUpdate {
                id: "n".into(),
                result: Ok(Vec::new()),
                activity: 0,
                captured_at_ms: h.now.wall_ms,
                lines: 10,
                recorded: false,
            },
        ),
        h.now,
    );
    h.app
        .update(Msg::attach_done(SessionKey::new(nug(), "n"), Ok(())), h.now);
    assert_eq!(h.titles(), vec!["alpha", "beta", "gamma"]);
    assert!(h.app.preview.cache.keys().all(|k| k.host.is_local()));
}

#[test]
fn the_archived_toggle_covers_every_machine() {
    let mut h = H::new(three(), vec![]);
    h.app.add_host("nugget");
    let mut old = sess("o", "old", None, Status::Stopped);
    old.archived_at = Some(1);
    h.host_status(
        "nugget",
        vec![old, sess("n", "one", None, Status::Idle)],
        vec![],
    );
    assert_eq!(
        h.titles(),
        vec!["@local", "alpha", "beta", "gamma", "@nugget", "one"]
    );
    h.key('A');
    assert_eq!(
        h.titles(),
        vec!["@local", "alpha", "beta", "gamma", "@nugget", "old", "one"]
    );
    assert!(h.app.flash.as_ref().unwrap().text.contains("(1)"));
    // a machine made known later follows the toggle too
    h.app.add_host("box");
    let mut gone = sess("g", "gone", None, Status::Stopped);
    gone.archived_at = Some(1);
    h.host_status("box", vec![gone], vec![]);
    assert!(h.titles().contains(&"gone".to_string()));
}

// ----- review findings of step 2A ------------------------------------------------

/// Showing or hiding archived sessions keeps the selected session (the key
/// is taken before the list is refiltered).
#[test]
fn the_archived_toggle_keeps_the_selected_session() {
    let mut sessions = three();
    sessions[0].archived_at = Some(WALL0 - 1000);
    let mut h = H::new(sessions, vec![]);
    assert_eq!(h.titles(), vec!["beta", "gamma"]);
    h.select_title("gamma");
    h.key('A');
    assert_eq!(h.titles(), vec!["alpha", "beta", "gamma"]);
    assert_eq!(h.selected(), "gamma");
    h.key('A');
    assert_eq!(h.selected(), "gamma");
    // and from the second one
    h.select_title("beta");
    h.key('A');
    assert_eq!(h.selected(), "beta");
}

/// A late preview reply of another session (here of a machine that went
/// away) leaves the capture in flight alone: no second capture goes out.
#[test]
fn a_late_preview_reply_of_another_session_keeps_the_marker() {
    let mut h = H::new(three(), vec![]);
    h.app.add_host("nugget");
    h.host_status(
        "nugget",
        vec![sess("n", "getaway", None, Status::Running)],
        vec![],
    );
    h.select_title("getaway");
    let fx = h.advance(200);
    let c = captures(&fx);
    assert_eq!(c.len(), 1, "{fx:?}");
    assert_eq!(c[0].host, nug());
    let (activity, lines) = (c[0].activity, c[0].lines);
    assert!(h.app.remove_host(&nug()));
    h.select_title("beta");
    let fx = h.advance(200);
    let c = captures(&fx);
    assert_eq!(c.len(), 1, "{fx:?}");
    assert_eq!(c[0].host, HostId::Local);
    let local = SessionKey::local(c[0].id.clone());
    assert_eq!(
        h.app.preview.in_flight.get(&HostId::Local).map(|f| &f.0),
        Some(&local)
    );
    // the removed machine's reply comes late
    let fx = h.app.update(
        Msg::preview(
            nug(),
            PreviewUpdate {
                id: "n".into(),
                result: Ok(crate::tui::ansi::parse("late")),
                activity,
                captured_at_ms: h.now.wall_ms,
                lines,
                recorded: false,
            },
        ),
        h.now,
    );
    // (no second capture of the local session while its first is out)
    assert!(captures(&fx).is_empty(), "{fx:?}");
    assert_eq!(
        h.app.preview.in_flight.get(&HostId::Local).map(|f| &f.0),
        Some(&local)
    );
    let fx = h.advance(200);
    assert!(captures(&fx).is_empty(), "{fx:?}");
}

/// The new-session dialog shortens a path with this machine's home only
/// for this machine (`~` would be expanded by the other one).
#[test]
fn the_new_dialog_keeps_another_machines_path_as_it_is() {
    let mut h = H::new(three(), vec![]);
    assert_eq!(
        h.app.settings.home.as_deref(),
        Some(std::path::Path::new("/home/u"))
    );
    h.app.add_host("nugget");
    let mut s = sess("n", "getaway", None, Status::Running);
    s.path = "/home/u/proj".into();
    h.host_status("nugget", vec![s], vec![]);
    h.select_title("getaway");
    h.key('n');
    let Mode::Dialog(Dialog::New(form)) = &h.app.mode else {
        panic!("no new dialog: {:?}", h.app.mode);
    };
    assert_eq!(form.host, nug());
    assert_eq!(form.path.value(), "/home/u/proj");
    // this machine's: shortened as before
    h.code(KeyCode::Esc);
    let mut s = sess("a", "alpha", None, Status::Idle);
    s.path = "/home/u/proj".into();
    h.status(vec![s], vec![]);
    h.select_title("alpha");
    h.key('n');
    let Mode::Dialog(Dialog::New(form)) = &h.app.mode else {
        panic!("no new dialog: {:?}", h.app.mode);
    };
    assert_eq!(form.path.value(), "~/proj");
}

// ----- machines of [hosts] (step 2B) ---------------------------------------------

mod machines {
    use super::*;
    use crate::core::api::{GroupCount, GroupSelection, Snapshot};
    use crate::core::hosts::{
        Cached, ClockOffset, Failure, Fetched, HostCmd, HostEvent, HostEventKind, HostState,
        Problem,
    };

    fn failed(problem: Problem, open: bool) -> HostState {
        HostState::Failed(Failure {
            problem,
            detail: format!("{problem:?} in detail"),
            connection_open: open,
        })
    }

    /// Every state a machine can be in.
    fn states() -> Vec<HostState> {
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

    fn sends(fx: &[Effect]) -> Vec<(&str, &HostCmd)> {
        fx.iter()
            .filter_map(|e| match e {
                Effect::Host(HostEffect::Send { host, cmd }) => Some((host.as_str(), cmd)),
                _ => None,
            })
            .collect()
    }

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

    fn group_saves(fx: &[Effect]) -> Vec<(u64, &str, &GroupSelection)> {
        fx.iter()
            .filter_map(|e| match e {
                Effect::Host(HostEffect::SaveGroups { req, host, groups }) => {
                    Some((*req, host.as_str(), groups))
                }
                _ => None,
            })
            .collect()
    }

    /// Its snapshot: these sessions and groups (counts in `all_groups`,
    /// ungrouped as ""), plus `extra` groups there that are not chosen.
    fn snap(sessions: &[Session], groups: &[Group], extra: &[&str]) -> Snapshot {
        let mut all: Vec<GroupCount> = groups
            .iter()
            .map(|g| GroupCount {
                name: g.name.clone(),
                sessions: sessions
                    .iter()
                    .filter(|s| s.group.as_deref() == Some(g.name.as_str()))
                    .count(),
                archived: 0,
            })
            .collect();
        let ungrouped = sessions.iter().filter(|s| s.group.is_none()).count();
        if ungrouped > 0 {
            all.push(GroupCount {
                name: String::new(),
                sessions: ungrouped,
                archived: 0,
            });
        }
        for e in extra {
            all.push(GroupCount {
                name: (*e).to_string(),
                sessions: 2,
                archived: 1,
            });
        }
        Snapshot {
            version: "9.9.9".into(),
            all_groups: all,
            groups: groups.to_vec(),
            sessions: sessions.to_vec(),
            panes: Some(snapshot(sessions, (WALL0 - 60_000) / 1000)),
            ..Snapshot::default()
        }
    }

    impl H {
        /// Machine nugget of [hosts] with groups `groups` chosen.
        fn machine(&mut self, groups: GroupSelection) {
            assert!(self.app.add_remote("nugget", "me@nugget", groups, None));
        }

        fn ev(&mut self, kind: HostEventKind) -> Vec<Effect> {
            self.app.update(
                Msg::host_event(HostEvent {
                    host: "nugget".into(),
                    kind,
                }),
                self.now,
            )
        }

        fn state(&mut self, s: HostState) -> Vec<Effect> {
            self.ev(HostEventKind::State(s))
        }

        /// An answer for the groups chosen now.
        fn fetched(&mut self, sessions: Vec<Session>, groups: Vec<Group>) -> Vec<Effect> {
            self.fetched_with(sessions, groups, None, &[])
        }

        fn fetched_with(
            &mut self,
            sessions: Vec<Session>,
            groups: Vec<Group>,
            clock: Option<ClockOffset>,
            extra: &[&str],
        ) -> Vec<Effect> {
            let f = Fetched {
                snapshot: snap(&sessions, &groups, extra),
                groups: self.link().groups.clone(),
                call: Duration::from_millis(40),
                rtt: Duration::from_millis(12),
                clock,
                received_ms: self.now.wall_ms,
            };
            self.ev(HostEventKind::Snapshot(Box::new(f)))
        }

        /// Connected with these sessions, the picker (if it opened) closed.
        fn connected(&mut self, sessions: Vec<Session>, groups: Vec<Group>) {
            self.state(HostState::Connected);
            self.fetched(sessions, groups);
            if matches!(self.app.mode, Mode::Dialog(Dialog::Groups(_))) {
                self.code(KeyCode::Esc);
            }
        }

        fn link(&self) -> &Link {
            self.app.world(&nug()).unwrap().link.as_ref().unwrap()
        }

        fn world_nug(&self) -> &World {
            self.app.world(&nug()).unwrap()
        }

        fn select_host(&mut self) {
            self.select_row(|r| matches!(r, Row::Host { host, .. } if *host == nug()));
        }

        fn flash_text(&self) -> String {
            self.app
                .flash
                .as_ref()
                .map(|f| f.text.clone())
                .unwrap_or_default()
        }

        fn picker(&self) -> &GroupPicker {
            match &self.app.mode {
                Mode::Dialog(Dialog::Groups(p)) => p,
                m => panic!("no picker: {m:?}"),
            }
        }
    }

    fn work() -> (Vec<Session>, Vec<Group>) {
        (
            vec![
                sess("n1", "getaway", Some("work"), Status::Running),
                sess("n2", "builder", Some("work"), Status::Waiting),
                sess("n3", "old", Some("work"), Status::Stopped),
            ],
            vec![group("work")],
        )
    }

    fn all_work() -> GroupSelection {
        GroupSelection::Groups(vec!["work".into()])
    }

    // ----- states ---------------------------------------------------------------

    #[test]
    fn a_machine_starts_not_connected_and_takes_every_state() {
        let mut h = H::new(three(), vec![]);
        h.machine(all_work());
        assert_eq!(h.link().state, HostState::NotConnected);
        assert_eq!(h.link().dest, "me@nugget");
        assert!(!h.world_nug().live());
        assert!(!h.world_nug().dimmed(), "nothing loaded");
        assert_eq!(
            h.titles(),
            vec!["@local", "alpha", "beta", "gamma", "@nugget"]
        );
        for s in states() {
            h.state(s.clone());
            assert_eq!(h.link().state, s);
            // (live only once connected and answered: nothing is fetched here)
            assert!(!h.world_nug().live(), "{s:?}");
            assert_eq!(
                h.link().needs_connect(),
                matches!(&s, HostState::NotConnected | HostState::Lost)
                    || matches!(&s, HostState::Failed(f) if !f.connection_open),
                "{s:?}"
            );
        }
        // connected and answered: live
        h.state(HostState::Connected);
        assert!(!h.world_nug().live());
        let (s, g) = work();
        h.fetched(s, g);
        assert!(h.world_nug().live());
    }

    #[test]
    fn state_changes_say_what_happened() {
        let mut h = H::new(three(), vec![]);
        h.machine(all_work());
        h.state(HostState::Connecting);
        h.state(failed(Problem::LoginFailed, false));
        let t = h.flash_text();
        assert!(t.contains("login failed"), "{t}");
        assert!(t.contains("agent-swarm host connect nugget"), "{t}");
        h.state(HostState::Connecting);
        h.state(failed(Problem::Unreachable, false));
        assert!(
            !h.flash_text().contains("host connect"),
            "{}",
            h.flash_text()
        );
        h.state(HostState::Connected);
        assert!(h.flash_text().contains("nugget connected"));
        h.state(HostState::Lost);
        let t = h.flash_text();
        assert!(t.contains("connection lost"), "{t}");
        assert!(t.contains("nothing logs in again"), "{t}");
    }

    #[test]
    fn a_failed_fetch_and_a_failed_disconnect_are_kept_for_the_preview() {
        let mut h = H::new(three(), vec![]);
        h.machine(all_work());
        let (s, g) = work();
        h.connected(s, g);
        h.ev(HostEventKind::FetchFailed {
            error: "no usable answer".into(),
            consecutive: 2,
        });
        assert_eq!(h.link().fetch_error, Some(("no usable answer".into(), 2)));
        // the next answer clears it
        let (s, g) = work();
        h.fetched(s, g);
        assert_eq!(h.link().fetch_error, None);
        h.ev(HostEventKind::DisconnectFailed("busy".into()));
        assert_eq!(h.link().disconnect_error.as_deref(), Some("busy"));
        assert!(h.flash_text().contains("disconnecting nugget failed: busy"));
        h.ev(HostEventKind::WorkerDied("boom".into()));
        assert_eq!(h.link().worker_died.as_deref(), Some("boom"));
        assert!(h.flash_text().contains("restart agent-swarm"));
        // no more connecting or picking for it
        h.select_host();
        assert!(sends(&h.key('C')).is_empty());
        assert!(!h.app.offers(Cmd::Connect));
        assert!(!h.app.offers(Cmd::HostGroups));
    }

    // ----- keys -----------------------------------------------------------------

    #[test]
    fn enter_on_a_machine_row_connects_it_when_it_has_no_connection_else_folds() {
        for s in states() {
            let mut h = H::new(three(), vec![]);
            h.machine(all_work());
            h.state(s.clone());
            h.select_host();
            let fx = h.code(KeyCode::Enter);
            if h.link().needs_connect() {
                assert_eq!(sends(&fx), vec![("nugget", &HostCmd::Connect)], "{s:?}");
                assert!(!h.world_nug().folded, "{s:?}");
                assert!(h.app.offers(Cmd::Attach), "{s:?}");
            } else {
                assert!(h.world_nug().folded, "{s:?}: {fx:?}");
                assert_eq!(
                    sends(&fx),
                    vec![("nugget", &HostCmd::Folded(true))],
                    "{s:?}"
                );
            }
        }
    }

    #[test]
    fn connect_key_connects_or_disconnects_the_machine_of_any_row() {
        for s in states() {
            let mut h = H::new(three(), vec![]);
            h.machine(GroupSelection::All);
            let (ss, g) = work();
            h.connected(ss, g);
            h.state(s.clone());
            let want: Vec<(&str, &HostCmd)> = match &s {
                HostState::Connecting => vec![],
                HostState::Connected | HostState::Waiting => {
                    vec![("nugget", &HostCmd::Disconnect)]
                }
                HostState::Failed(f) if f.connection_open => {
                    vec![("nugget", &HostCmd::Disconnect)]
                }
                _ => vec![("nugget", &HostCmd::Connect)],
            };
            // its row, a group row and a session row of it
            h.select_host();
            assert_eq!(sends(&h.key('C')), want, "{s:?} host row");
            h.select_row(|r| matches!(r, Row::Group { host, .. } if *host == nug()));
            assert_eq!(sends(&h.key('C')), want, "{s:?} group row");
            h.select_title("getaway");
            assert_eq!(sends(&h.key('C')), want, "{s:?} session row");
            assert!(h.app.offers(Cmd::Connect));
            // this machine's rows: nothing to connect
            h.select_title("alpha");
            assert!(sends(&h.key('C')).is_empty());
            assert!(
                h.flash_text().contains("needs no connection"),
                "{}",
                h.flash_text()
            );
            assert!(!h.app.offers(Cmd::Connect));
            assert!(!h.app.offers(Cmd::HostGroups));
        }
    }

    #[test]
    fn without_machines_the_new_keys_do_nothing() {
        let mut h = H::new(three(), vec![]);
        assert!(h.key('C').is_empty());
        assert!(h.key('p').is_empty());
        assert!(h.app.flash.is_none());
        assert_eq!(h.app.mode, Mode::Normal);
        assert!(!h.app.offers(Cmd::Connect));
        assert!(!h.app.offers(Cmd::HostGroups));
        assert!(!h.app.action_listed(Cmd::Connect));
        assert!(!h.app.action_listed(Cmd::HostGroups));
        assert!(h.app.action_listed(Cmd::Quit));
    }

    #[test]
    fn another_machines_session_attaches_only_while_connected_and_running() {
        let mut h = H::new(three(), vec![]);
        h.machine(all_work());
        let (s, g) = work();
        h.connected(s, g);
        // running: attach, carrying its machine
        h.select_title("getaway");
        assert!(h.app.offers(Cmd::Attach));
        assert_eq!(
            h.code(KeyCode::Enter),
            vec![Effect::Attach(SessionKey::new(nug(), "n1"))]
        );
        // stopped: start there, then attach (asks first)
        h.select_title("old");
        assert!(h.app.offers(Cmd::Attach));
        assert!(h.code(KeyCode::Enter).is_empty());
        let Mode::Dialog(Dialog::Confirm(c)) = &h.app.mode else {
            panic!("confirm expected: {:?}", h.app.mode)
        };
        assert_eq!(
            c.kind,
            ConfirmKind::StartAttach(SessionKey::new(nug(), "n3"))
        );
        h.code(KeyCode::Esc);
        // its other actions are offered while it is connected
        h.select_title("getaway");
        for c in [
            Cmd::Stop,
            Cmd::Restart,
            Cmd::Delete,
            Cmd::Rename,
            Cmd::Move,
            Cmd::New,
            Cmd::NewChild,
        ] {
            assert!(h.app.offers(c), "{c:?}");
        }
        for c in [
            Cmd::Attach,
            Cmd::Connect,
            Cmd::HostGroups,
            Cmd::Collapse,
            Cmd::Filter,
        ] {
            assert!(h.app.offers(c), "{c:?}");
        }
        let fx = h.key('s');
        let r = requests(&fx);
        assert!(!r.is_empty() && r.iter().all(|r| r.host == nug()), "{fx:?}");
        // the connection goes: no attach, no action, says why
        h.state(HostState::Lost);
        h.select_title("getaway");
        assert!(!h.app.offers(Cmd::Attach));
        assert!(!h.app.offers(Cmd::Stop));
        assert!(h.code(KeyCode::Enter).is_empty());
        let t = h.flash_text();
        assert!(t.contains("connection to nugget was lost"), "{t}");
        assert!(t.contains("C connects"), "{t}");
    }

    #[test]
    fn an_archived_session_there_says_to_unarchive_it_there() {
        let mut h = H::new(three(), vec![]);
        h.machine(GroupSelection::All);
        let mut s = sess("abcdef123456", "ancient", None, Status::Stopped);
        s.archived_at = Some(WALL0 - 1000);
        h.connected(vec![s], vec![]);
        h.key('A');
        h.select_title("ancient");
        h.code(KeyCode::Enter);
        let t = h.flash_text();
        assert!(
            t.contains("agent-swarm -H nugget session unarchive abcdef12"),
            "{t}"
        );
        // this machine's: as before
        let mut l = sess("aaaaaaaa1", "mine", None, Status::Stopped);
        l.archived_at = Some(WALL0 - 1000);
        h.status(vec![l], vec![]);
        h.select_title("mine");
        h.code(KeyCode::Enter);
        let t = h.flash_text();
        assert!(
            t.contains("(agent-swarm session unarchive aaaaaaaa)"),
            "{t}"
        );
    }

    // ----- the group picker -------------------------------------------------------

    #[test]
    fn the_picker_opens_by_itself_once_after_the_first_connect_without_groups() {
        let mut h = H::new(three(), vec![]);
        h.machine(GroupSelection::Nothing);
        h.state(HostState::Connected);
        h.fetched_with(vec![], vec![], None, &["work", "play"]);
        let p = h.picker();
        assert!(p.auto);
        assert_eq!(p.host, nug());
        let names: Vec<&str> = p.lines.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(names, vec!["work", "play"]);
        assert!(!p.all && p.lines.iter().all(|l| !l.checked));
        h.code(KeyCode::Esc);
        assert_eq!(h.app.mode, Mode::Normal);
        // not again: the next answer, a reconnect
        h.fetched_with(vec![], vec![], None, &["work", "play"]);
        h.state(HostState::Lost);
        h.state(HostState::Connected);
        h.fetched_with(vec![], vec![], None, &["work", "play"]);
        assert_eq!(h.app.mode, Mode::Normal);
        // with groups chosen it never opens
        let mut h = H::new(three(), vec![]);
        h.machine(all_work());
        h.state(HostState::Connected);
        h.fetched_with(vec![], vec![], None, &["play"]);
        assert_eq!(h.app.mode, Mode::Normal);
    }

    #[test]
    fn the_picker_waits_for_another_dialog_and_does_not_open_then() {
        let mut h = H::new(three(), vec![]);
        h.machine(GroupSelection::Nothing);
        h.key('/');
        h.state(HostState::Connected);
        h.fetched_with(vec![], vec![], None, &["work"]);
        assert!(matches!(h.app.mode, Mode::Filter(_)));
        assert!(!h.link().picker_opened);
        h.code(KeyCode::Esc);
        h.fetched_with(vec![], vec![], None, &["work"]);
        assert!(h.picker().auto);
    }

    #[test]
    fn the_picker_ticks_and_saves_groups() {
        let mut h = H::new(three(), vec![]);
        h.machine(all_work());
        let (s, g) = work();
        h.state(HostState::Connected);
        h.fetched_with(s, g, None, &["play"]);
        h.select_host();
        h.key('p');
        let p = h.picker().clone();
        assert!(!p.auto);
        assert_eq!(p.selection(), all_work());
        assert!(p.ticked(1) && !p.ticked(2));
        // tick "play" (line 2), save
        h.code(KeyCode::Down);
        h.code(KeyCode::Down);
        h.key(' ');
        let want = GroupSelection::Groups(vec!["work".into(), "play".into()]);
        assert_eq!(h.picker().selection(), want);
        let fx = h.code(KeyCode::Enter);
        let saves = group_saves(&fx);
        assert_eq!(saves.len(), 1, "{fx:?}");
        assert_eq!((saves[0].1, saves[0].2), ("nugget", &want));
        let req = saves[0].0;
        assert!(h.picker().busy.is_some());
        // keys while saving change nothing but are kept in the dialog
        h.code(KeyCode::Up);
        let fx = h.key(' ');
        assert!(group_saves(&fx).is_empty(), "{fx:?}");
        assert_eq!(h.picker().selection(), want, "Space while saving");
        let fx = h.code(KeyCode::Enter);
        assert!(group_saves(&fx).is_empty(), "a second save: {fx:?}");
        assert_eq!(h.picker().selection(), want);
        assert_eq!(h.picker().busy, Some(req));
        assert!(
            sends(&h.app.update(
                Msg::HostGroupsSaved {
                    req,
                    host: "nugget".into(),
                    groups: want.clone(),
                    result: Ok("~/.config/agent-swarm/config.toml".into()),
                },
                h.now
            ))
            .contains(&("nugget", &HostCmd::SetGroups(want.clone())))
        );
        assert_eq!(h.app.mode, Mode::Normal);
        assert_eq!(h.link().groups, want);
        assert!(h.flash_text().contains("saved"), "{}", h.flash_text());
    }

    #[test]
    fn all_groups_ticks_everything_and_unticking_keeps_what_was_shown() {
        let mut h = H::new(three(), vec![]);
        h.machine(GroupSelection::Nothing);
        h.state(HostState::Connected);
        h.fetched_with(vec![], vec![], None, &["a", "b"]);
        h.key(' ');
        assert_eq!(h.picker().selection(), GroupSelection::All);
        assert!(h.picker().ticked(1) && h.picker().ticked(2));
        // unticking one leaves the others
        h.code(KeyCode::Down);
        h.key(' ');
        assert_eq!(
            h.picker().selection(),
            GroupSelection::Groups(vec!["b".into()])
        );
        // all on and off again: every group stays ticked
        h.code(KeyCode::Home);
        h.key(' ');
        h.key(' ');
        assert_eq!(
            h.picker().selection(),
            GroupSelection::Groups(vec!["a".into(), "b".into()])
        );
        // nothing at all
        h.code(KeyCode::Down);
        h.key(' ');
        h.code(KeyCode::Down);
        h.key(' ');
        assert_eq!(h.picker().selection(), GroupSelection::Groups(vec![]));
        // past the ends
        for _ in 0..5 {
            h.code(KeyCode::Down);
        }
        assert_eq!(h.picker().selected, 2);
        h.key('g');
        assert_eq!(h.picker().selected, 0);
        h.key('G');
        assert_eq!(h.picker().selected, 2);
    }

    #[test]
    fn a_chosen_group_missing_there_is_listed_and_can_be_unticked() {
        let mut h = H::new(three(), vec![]);
        h.machine(GroupSelection::Groups(vec!["work".into(), "gone".into()]));
        let (s, g) = work();
        h.connected(s, g);
        assert_eq!(h.link().missing_groups(), vec!["gone".to_string()]);
        h.select_host();
        h.key('p');
        let p = h.picker();
        let gone = p.lines.iter().find(|l| l.name == "gone").unwrap();
        assert!(gone.checked && !gone.exists);
    }

    #[test]
    fn the_ungrouped_sessions_chosen_without_any_now_are_a_line_that_exists() {
        let mut h = H::new(three(), vec![]);
        h.machine(GroupSelection::Groups(vec!["".into(), "work".into()]));
        let (s, g) = work();
        h.connected(s, g);
        assert!(h.link().missing_groups().is_empty());
        h.select_host();
        h.key('p');
        let p = h.picker();
        let ungrouped: Vec<&PickerLine> = p.lines.iter().filter(|l| l.name.is_empty()).collect();
        assert_eq!(ungrouped.len(), 1, "{:?}", p.lines);
        let u = ungrouped[0];
        assert!(u.exists && u.checked, "{u:?}");
        assert_eq!((u.sessions, u.archived), (0, 0));
        // untouched: nothing to save
        assert!(group_saves(&h.code(KeyCode::Enter)).is_empty());
        // unticking "all" keeps it ticked as a group there
        h.key('p');
        h.key(' ');
        h.key(' ');
        assert!(
            h.picker().lines.iter().all(|l| l.checked),
            "{:?}",
            h.picker().lines
        );
    }

    #[test]
    fn esc_cancels_the_picker_and_an_unchanged_one_just_closes() {
        let mut h = H::new(three(), vec![]);
        h.machine(all_work());
        let (s, g) = work();
        h.connected(s, g);
        h.select_host();
        h.key('p');
        h.key(' ');
        assert!(h.code(KeyCode::Esc).is_empty());
        assert_eq!(h.app.mode, Mode::Normal);
        assert_eq!(h.link().groups, all_work());
        h.key('p');
        assert!(h.code(KeyCode::Enter).is_empty());
        assert_eq!(h.app.mode, Mode::Normal);
    }

    /// What decides whether the picker opens by itself again and what is
    /// shown and saved for the machine.
    fn picker_state(h: &H) -> (GroupSelection, bool, Mode, GroupSelection) {
        (
            h.link().groups.clone(),
            h.link().picker_opened,
            h.app.mode.clone(),
            h.app.groups_base(&nug()),
        )
    }

    /// Nothing chosen for nugget, connected, its first answer with groups
    /// "work" and "play": the picker open by itself.
    fn auto_picker() -> H {
        let mut h = H::new(three(), vec![]);
        h.machine(GroupSelection::Nothing);
        h.state(HostState::Connected);
        h.fetched_with(vec![], vec![], None, &["work", "play"]);
        assert!(h.picker().auto);
        h
    }

    #[test]
    fn enter_on_the_picker_that_opened_by_itself_untouched_saves_nothing() {
        let mut h = auto_picker();
        let fx = h.code(KeyCode::Enter);
        assert!(group_saves(&fx).is_empty(), "{fx:?}");
        assert_eq!(h.app.mode, Mode::Normal);
        assert_eq!(h.link().groups, GroupSelection::Nothing);
        assert!(!h.flash_text().contains("saved"), "{}", h.flash_text());
        // moving the cursor is no edit
        let mut h = auto_picker();
        h.code(KeyCode::Down);
        h.code(KeyCode::End);
        assert!(group_saves(&h.code(KeyCode::Enter)).is_empty());
        assert_eq!(h.link().groups, GroupSelection::Nothing);
    }

    #[test]
    fn esc_and_an_untouched_enter_leave_the_same_state_behind() {
        let mut esc = auto_picker();
        esc.code(KeyCode::Esc);
        let mut enter = auto_picker();
        enter.code(KeyCode::Enter);
        assert_eq!(picker_state(&esc), picker_state(&enter));
        // and neither opens it again by itself
        for h in [&mut esc, &mut enter] {
            h.fetched_with(vec![], vec![], None, &["work", "play"]);
            assert_eq!(h.app.mode, Mode::Normal);
        }
    }

    #[test]
    fn an_untouched_enter_on_a_list_or_on_all_closes_without_a_save() {
        for chosen in [
            all_work(),
            GroupSelection::All,
            GroupSelection::Groups(vec![]),
        ] {
            let mut h = H::new(three(), vec![]);
            h.machine(chosen.clone());
            let (s, g) = work();
            h.connected(s, g);
            h.select_host();
            h.key('p');
            let fx = h.code(KeyCode::Enter);
            assert!(group_saves(&fx).is_empty(), "{chosen:?}: {fx:?}");
            assert_eq!(h.app.mode, Mode::Normal, "{chosen:?}");
            assert_eq!(h.link().groups, chosen);
        }
    }

    #[test]
    fn ticking_and_unticking_again_is_an_edit_and_saves() {
        // nothing chosen yet: a line ticked and unticked chooses no group
        let mut h = auto_picker();
        h.code(KeyCode::Down);
        h.key(' ');
        h.key(' ');
        let fx = h.code(KeyCode::Enter);
        let saves = group_saves(&fx);
        assert_eq!(saves.len(), 1, "{fx:?}");
        assert_eq!(saves[0].2, &GroupSelection::Groups(vec![]));
        // "all" on and off again too
        let mut h = auto_picker();
        h.key(' ');
        h.key(' ');
        let fx = h.code(KeyCode::Enter);
        let saves = group_saves(&fx);
        assert_eq!(saves.len(), 1, "{fx:?}");
        assert_eq!(
            saves[0].2,
            &GroupSelection::Groups(vec!["work".into(), "play".into()])
        );
    }

    #[test]
    fn a_failing_save_is_shown_in_the_picker_and_changes_nothing() {
        let mut h = H::new(three(), vec![]);
        h.machine(all_work());
        let (s, g) = work();
        h.connected(s, g);
        h.select_host();
        h.key('p');
        h.key(' ');
        let fx = h.code(KeyCode::Enter);
        let req = group_saves(&fx)[0].0;
        let fx = h.app.update(
            Msg::HostGroupsSaved {
                req,
                host: "nugget".into(),
                groups: GroupSelection::All,
                result: Err("config.toml: read-only".into()),
            },
            h.now,
        );
        assert!(sends(&fx).is_empty(), "{fx:?}");
        let p = h.picker();
        assert!(p.busy.is_none());
        assert!(p.error.as_deref().unwrap().contains("read-only"));
        assert_eq!(h.link().groups, all_work());
        // a late answer after the picker closed: a flash
        h.code(KeyCode::Esc);
        h.app.update(
            Msg::HostGroupsSaved {
                req: 999,
                host: "nugget".into(),
                groups: GroupSelection::All,
                result: Err("nope".into()),
            },
            h.now,
        );
        assert!(h.flash_text().contains("nope"));
        assert_eq!(h.link().groups, all_work());
    }

    #[test]
    fn the_picker_key_needs_the_machines_groups_known() {
        let mut h = H::new(three(), vec![]);
        h.machine(all_work());
        h.select_host();
        assert!(!h.app.offers(Cmd::HostGroups));
        h.key('p');
        assert_eq!(h.app.mode, Mode::Normal);
        assert!(
            h.flash_text().contains("not known yet"),
            "{}",
            h.flash_text()
        );
    }

    #[test]
    fn groups_saved_while_connected_drop_the_rows_no_longer_chosen() {
        let mut h = H::new(three(), vec![]);
        h.machine(GroupSelection::All);
        let mut s = work().0;
        s.push(sess("p1", "player", Some("play"), Status::Idle));
        h.connected(s, vec![group("work"), group("play")]);
        assert!(h.titles().contains(&"player".to_string()));
        let fx = h.app.update(
            Msg::HostGroupsSaved {
                req: 1,
                host: "nugget".into(),
                groups: all_work(),
                result: Ok("x".into()),
            },
            h.now,
        );
        assert!(sends(&fx).contains(&("nugget", &HostCmd::SetGroups(all_work()))));
        assert!(!h.titles().contains(&"player".to_string()));
        assert!(h.titles().contains(&"getaway".to_string()));
        // an answer still for the old groups: its facts only
        let mut s = work().0;
        s.push(sess("p1", "player", Some("play"), Status::Idle));
        let f = Fetched {
            snapshot: snap(&s, &[group("work"), group("play")], &[]),
            groups: GroupSelection::All,
            call: Duration::from_millis(1),
            rtt: Duration::from_millis(77),
            clock: None,
            received_ms: h.now.wall_ms,
        };
        h.ev(HostEventKind::Snapshot(Box::new(f)));
        assert!(!h.titles().contains(&"player".to_string()));
        assert_eq!(h.link().rtt, Some(Duration::from_millis(77)));
    }

    // ----- folds ------------------------------------------------------------------

    #[test]
    fn folds_of_a_machine_are_stored_under_its_own_key() {
        let mut h = H::new(
            vec![sess("a", "alpha", Some("work"), Status::Idle)],
            vec![group("work")],
        );
        h.machine(all_work());
        let (s, g) = work();
        h.connected(s, g);
        // its group "work"
        h.select_row(|r| matches!(r, Row::Group { host, .. } if *host == nug()));
        let fx = h.code(KeyCode::Enter);
        assert_eq!(
            views(&fx),
            vec![(
                "tui.host.nugget",
                r#"{"collapsed":["work"],"folded":false}"#
            )]
        );
        assert!(runs(&fx).is_empty(), "nothing for this machine: {fx:?}");
        assert!(h.world_nug().collapsed.contains(&Some("work".into())));
        assert!(!h.app.local.collapsed.contains(&Some("work".into())));
        // this machine's "work": its database, not the meta key
        h.select_row(|r| matches!(r, Row::Group { host, .. } if host.is_local()));
        let fx = h.code(KeyCode::Enter);
        assert!(views(&fx).is_empty(), "{fx:?}");
        assert!(
            runs(&fx)
                .iter()
                .any(|a| matches!(a, Action::SetCollapsed { .. }))
        );
        // the machine's row
        h.select_host();
        let fx = h.code(KeyCode::Enter);
        assert_eq!(
            views(&fx),
            vec![("tui.host.nugget", r#"{"collapsed":["work"],"folded":true}"#)]
        );
        assert!(sends(&fx).contains(&("nugget", &HostCmd::Folded(true))));
        let fx = h.code(KeyCode::Enter);
        assert!(sends(&fx).contains(&("nugget", &HostCmd::Folded(false))));
    }

    #[test]
    fn stored_folds_are_restored_and_never_shared_with_a_group_here() {
        let mut h = H::new(
            vec![sess("a", "alpha", Some("work"), Status::Idle)],
            vec![group("work")],
        );
        assert!(h.app.add_remote(
            "nugget",
            "nugget",
            all_work(),
            Some(r#"{"folded":false,"collapsed":["work",null]}"#)
        ));
        let (s, g) = work();
        h.connected(s, g);
        assert!(h.world_nug().collapsed.contains(&Some("work".into())));
        assert!(h.world_nug().collapsed.contains(&None));
        assert!(!h.app.local.collapsed.contains(&Some("work".into())));
        assert!(h.titles().contains(&"+work".to_string()));
        assert!(h.titles().contains(&"alpha".to_string()));
        // folded
        assert!(h.app.add_remote(
            "uplink",
            "uplink",
            GroupSelection::All,
            Some(r#"{"folded":true}"#)
        ));
        assert!(h.app.world(&HostId::remote("uplink")).unwrap().folded);
        // unreadable: nothing
        for bad in ["", "{", "[]", r#"{"folded":"yes","collapsed":7}"#] {
            let (f, c) = parse_view(bad);
            assert!(!f && c.is_empty(), "{bad:?}");
        }
    }

    // ----- cached rows, counts, clock ---------------------------------------------------

    #[test]
    fn a_cache_shows_dimmed_rows_that_are_not_counted() {
        let mut h = H::new(three(), vec![]);
        h.machine(all_work());
        let (s, g) = work();
        let c = Cached {
            snapshot: snap(&s, &g, &[]),
            saved_ms: WALL0 - 240_000,
            age: Duration::from_secs(240),
            clock: None,
        };
        h.ev(HostEventKind::Cached(Box::new(c.clone())));
        assert!(h.world_nug().dimmed());
        assert_eq!(h.link().data_ms, Some(WALL0 - 240_000));
        assert!(h.titles().contains(&"getaway".to_string()));
        assert_eq!(h.app.counted_sessions().count(), 3, "this machine's only");
        assert_eq!(h.app.listed_sessions().count(), 6);
        // next waiting skips it
        assert!(!h.app.offers(Cmd::NextWaiting));
        // the picker can be opened from what the cache knows
        h.select_host();
        assert!(h.app.offers(Cmd::HostGroups));
        // connected: still the cache until the first answer
        h.state(HostState::Connected);
        assert!(h.world_nug().dimmed());
        assert_eq!(h.app.counted_sessions().count(), 3);
        assert!(!h.app.offers(Cmd::NextWaiting));
        // answered: counted
        h.fetched(s, g);
        assert!(!h.world_nug().dimmed());
        assert_eq!(h.app.counted_sessions().count(), 6);
        assert!(h.app.offers(Cmd::NextWaiting));
        // a cache when something is shown is ignored
        h.state(HostState::Lost);
        let mut c = c;
        c.saved_ms = WALL0 - 999_000;
        h.ev(HostEventKind::Cached(Box::new(c)));
        assert_eq!(h.link().data_ms, Some(WALL0));
    }

    #[test]
    fn groups_saved_while_not_connected_drop_the_cached_rows() {
        let mut h = H::new(three(), vec![]);
        h.machine(all_work());
        let (s, g) = work();
        h.ev(HostEventKind::Cached(Box::new(Cached {
            snapshot: snap(&s, &g, &["play"]),
            saved_ms: WALL0 - 1000,
            age: Duration::from_secs(1),
            clock: None,
        })));
        assert!(h.titles().contains(&"getaway".to_string()));
        let fx = h.app.update(
            Msg::HostGroupsSaved {
                req: 3,
                host: "nugget".into(),
                groups: GroupSelection::All,
                result: Ok("x".into()),
            },
            h.now,
        );
        assert!(sends(&fx).contains(&("nugget", &HostCmd::SetGroups(GroupSelection::All))));
        assert!(!h.titles().contains(&"getaway".to_string()));
        assert!(!h.world_nug().loaded);
        assert_eq!(h.link().data_ms, None);
    }

    #[test]
    fn ages_there_use_its_clock_when_the_offset_is_applied() {
        for (ms, applied_s) in [
            (600_000i64, 600i64),
            (-600_000, -600),
            (1_500, 0),
            (-1_500, 0),
        ] {
            let mut h = H::new(three(), vec![]);
            h.machine(all_work());
            h.state(HostState::Connected);
            let (s, g) = work();
            h.fetched_with(s, g, Some(ClockOffset::from_ms(ms)), &[]);
            assert_eq!(h.link().clock_s(), applied_s, "{ms}");
            assert_eq!(h.app.now_for(&nug()), WALL0 + applied_s * 1000, "{ms}");
            assert_eq!(h.app.now_for(&HostId::Local), WALL0);
        }
        // none measured
        let mut h = H::new(three(), vec![]);
        h.machine(all_work());
        assert_eq!(h.app.now_for(&nug()), WALL0);
    }

    #[test]
    fn the_filter_matches_the_machine_name_and_next_waiting_skips_unconnected_ones() {
        let mut h = H::new(three(), vec![]);
        h.machine(all_work());
        let (s, g) = work();
        h.connected(s, g);
        h.key('/');
        h.typ("nugget");
        h.code(KeyCode::Enter);
        let t = h.titles();
        assert!(t.contains(&"getaway".to_string()), "{t:?}");
        assert!(!t.contains(&"alpha".to_string()), "{t:?}");
        // "local" is this machine's name
        h.key('/');
        for _ in 0..6 {
            h.code(KeyCode::Backspace);
        }
        h.typ("local");
        h.code(KeyCode::Enter);
        let t = h.titles();
        assert!(t.contains(&"alpha".to_string()), "{t:?}");
        assert!(!t.contains(&"getaway".to_string()), "{t:?}");
        h.key('/');
        for _ in 0..5 {
            h.code(KeyCode::Backspace);
        }
        h.code(KeyCode::Enter);
        // its waiting session: found while connected, skipped when not
        h.select_title("alpha");
        h.key('w');
        assert_eq!(h.selected(), "builder");
        h.state(HostState::Lost);
        h.select_title("alpha");
        h.key('w');
        assert_eq!(h.selected(), "alpha");
        assert!(!h.app.offers(Cmd::NextWaiting));
    }

    #[test]
    fn a_machine_that_is_gone_or_unknown_takes_no_reports() {
        let mut h = H::new(three(), vec![]);
        h.machine(all_work());
        let (s, g) = work();
        h.connected(s, g);
        assert!(h.app.remove_host(&nug()));
        let before = h.titles();
        h.state(HostState::Lost);
        let (s, g) = work();
        h.fetched_with_groups_gone(s, g);
        h.ev(HostEventKind::WorkerDied("x".into()));
        assert_eq!(h.titles(), before);
        assert!(h.app.world(&nug()).is_none());
        // a machine made known without a link (none of [hosts]) too
        h.app.add_host("nugget");
        h.state(HostState::Connected);
        assert!(h.world_nug().link.is_none());
        assert!(
            h.app
                .update(
                    Msg::HostGroupsSaved {
                        req: 1,
                        host: "ghost".into(),
                        groups: GroupSelection::All,
                        result: Ok("x".into())
                    },
                    h.now
                )
                .is_empty()
        );
    }

    impl H {
        fn fetched_with_groups_gone(&mut self, s: Vec<Session>, g: Vec<Group>) {
            let f = Fetched {
                snapshot: snap(&s, &g, &[]),
                groups: all_work(),
                call: Duration::ZERO,
                rtt: Duration::ZERO,
                clock: None,
                received_ms: 0,
            };
            self.ev(HostEventKind::Snapshot(Box::new(f)));
        }
    }

    #[test]
    fn a_failed_pass_there_keeps_its_rows_and_shows_the_error() {
        let mut h = H::new(three(), vec![]);
        h.machine(all_work());
        let (s, g) = work();
        h.connected(s, g);
        let f = Fetched {
            snapshot: Snapshot {
                error: Some("database locked".into()),
                ..Snapshot::default()
            },
            groups: all_work(),
            call: Duration::ZERO,
            rtt: Duration::ZERO,
            clock: None,
            received_ms: WALL0,
        };
        h.ev(HostEventKind::Snapshot(Box::new(f)));
        assert!(h.titles().contains(&"getaway".to_string()));
        assert_eq!(h.world_nug().pass_error.as_deref(), Some("database locked"));
    }

    // ----- previews -----------------------------------------------------------------

    #[test]
    fn another_machines_preview_is_asked_at_most_once_a_second_and_never_unconnected() {
        let mut h = H::new(three(), vec![]);
        h.machine(all_work());
        let (s, g) = work();
        // cached: never asked
        h.ev(HostEventKind::Cached(Box::new(Cached {
            snapshot: snap(&s, &g, &[]),
            saved_ms: WALL0,
            age: Duration::ZERO,
            clock: None,
        })));
        h.select_title("getaway");
        for _ in 0..5 {
            assert!(captures(&h.advance(500)).is_empty());
        }
        // connected and answered: asked at once
        let mut fx = h.state(HostState::Connected);
        // (its pane is busy there: refreshed as long as it is)
        let mut sn = snap(&s, &g, &[]);
        sn.panes = Some(snapshot(&s, WALL0 / 1000 + 3600));
        let f = Fetched {
            snapshot: sn,
            groups: all_work(),
            call: Duration::ZERO,
            rtt: Duration::ZERO,
            clock: None,
            received_ms: WALL0,
        };
        fx.extend(h.ev(HostEventKind::Snapshot(Box::new(f))));
        let c = captures(&fx);
        assert_eq!(c.len(), 1, "{fx:?}");
        assert_eq!(c[0].host, nug());
        let (activity, lines) = (c[0].activity, c[0].lines);
        // its answer, at once: active, so refreshed, but not within 1 s
        let fx = h.app.update(
            Msg::preview(
                nug(),
                PreviewUpdate {
                    id: "n1".into(),
                    result: Ok(crate::tui::ansi::parse("out")),
                    activity: h.now.wall_ms / 1000,
                    captured_at_ms: h.now.wall_ms,
                    lines,
                    recorded: false,
                },
            ),
            h.now,
        );
        let _ = activity;
        assert!(captures(&fx).is_empty());
        let mut asked = Vec::new();
        for i in 0..40 {
            let fx = h.advance(50);
            if !captures(&fx).is_empty() {
                asked.push(i);
                let c = captures(&fx)[0].clone();
                h.app.update(
                    Msg::preview(
                        nug(),
                        PreviewUpdate {
                            id: c.id,
                            result: Ok(crate::tui::ansi::parse("out")),
                            activity: h.now.wall_ms / 1000,
                            captured_at_ms: h.now.wall_ms,
                            lines: c.lines,
                            recorded: false,
                        },
                    ),
                    h.now,
                );
            }
        }
        assert!(!asked.is_empty());
        for w in asked.windows(2) {
            assert!(w[1] - w[0] >= 20, "{asked:?}");
        }
        // the connection goes: no more
        h.state(HostState::Lost);
        for _ in 0..10 {
            assert!(captures(&h.advance(500)).is_empty());
        }
    }

    // ----- review fixes: liveness, selection, previews --------------------------------

    impl H {
        /// An answer for the groups chosen now with this snapshot and clock.
        fn fetched_snap(&mut self, snapshot: Snapshot, clock: Option<ClockOffset>) -> Vec<Effect> {
            let f = Fetched {
                snapshot,
                groups: self.link().groups.clone(),
                call: Duration::from_millis(40),
                rtt: Duration::from_millis(12),
                clock,
                received_ms: self.now.wall_ms,
            };
            self.ev(HostEventKind::Snapshot(Box::new(f)))
        }

        fn cached_work(&mut self) {
            let (s, g) = work();
            self.ev(HostEventKind::Cached(Box::new(Cached {
                snapshot: snap(&s, &g, &[]),
                saved_ms: WALL0 - 240_000,
                age: Duration::from_secs(240),
                clock: None,
            })));
        }

        fn preview_of(&mut self, c: &CaptureRequest, result: Result<&str, PreviewError>) {
            let p = PreviewUpdate {
                id: c.id.clone(),
                result: result.map(crate::tui::ansi::parse),
                activity: c.activity,
                captured_at_ms: self.now.wall_ms,
                lines: c.lines,
                recorded: false,
            };
            self.app.update(Msg::preview(c.host.clone(), p), self.now);
        }
    }

    /// What is shown of nugget is what was known before: dimmed, not
    /// counted, not offered, never attached or previewed.
    fn assert_not_live(h: &mut H, what: &str) {
        assert!(!h.world_nug().live(), "{what}");
        assert!(h.world_nug().dimmed(), "{what}");
        assert_eq!(h.app.counted_sessions().count(), 3, "{what}");
        assert!(!h.app.offers(Cmd::NextWaiting), "{what}");
        h.select_title("getaway");
        assert!(!h.app.offers(Cmd::Attach), "{what}");
        let fx = h.code(KeyCode::Enter);
        assert!(fx.is_empty(), "{what}: {fx:?}");
        let t = h.flash_text();
        assert!(!t.is_empty(), "{what}: Enter says why not");
        for _ in 0..4 {
            assert!(captures(&h.advance(500)).is_empty(), "{what}");
        }
    }

    fn assert_live(h: &mut H, what: &str) {
        assert!(h.world_nug().live(), "{what}");
        assert!(!h.world_nug().dimmed(), "{what}");
        assert_eq!(h.app.counted_sessions().count(), 6, "{what}");
        assert!(h.app.offers(Cmd::NextWaiting), "{what}");
        h.select_title("getaway");
        assert!(h.app.offers(Cmd::Attach), "{what}");
        assert_eq!(
            h.code(KeyCode::Enter),
            vec![Effect::Attach(SessionKey::new(nug(), "n1"))],
            "{what}"
        );
    }

    #[test]
    fn cached_rows_stay_dimmed_until_the_first_answer_after_each_connect() {
        let mut h = H::new(three(), vec![]);
        h.machine(all_work());
        h.cached_work();
        assert_not_live(&mut h, "cache, not connected");
        // connected, nothing fetched yet: still what the cache knows
        h.state(HostState::Connected);
        assert_not_live(&mut h, "connected, cache only");
        let t = h.flash_text();
        assert!(t.contains("waiting for its first answer"), "{t}");
        assert!(!t.contains("C connects"), "C would disconnect: {t}");
        let (s, g) = work();
        h.fetched(s, g);
        assert_live(&mut h, "answered");
        // lost and connected again: the last answer is old again
        h.state(HostState::Lost);
        assert_not_live(&mut h, "lost");
        h.state(HostState::Connected);
        assert_not_live(&mut h, "reconnected");
        let (s, g) = work();
        h.fetched(s, g);
        assert_live(&mut h, "answered again");
    }

    #[test]
    fn a_fresh_answer_equal_to_the_cache_makes_the_rows_live_and_previews_them() {
        let mut h = H::new(three(), vec![]);
        h.machine(all_work());
        h.cached_work();
        h.select_title("getaway");
        h.state(HostState::Connected);
        assert!(captures(&h.advance(500)).is_empty());
        // (the same sessions and panes as the cache: nothing else changes)
        let (s, g) = work();
        let mut fx = h.fetched(s, g);
        fx.extend(h.advance(200));
        assert!(h.world_nug().live());
        let c = captures(&fx);
        assert_eq!(c.len(), 1, "{fx:?}");
        assert_eq!(c[0].host, nug());
    }

    #[test]
    fn a_dead_worker_leaves_its_rows_dimmed_and_not_counted() {
        let mut h = H::new(three(), vec![]);
        h.machine(all_work());
        let (s, g) = work();
        h.connected(s, g);
        assert!(h.world_nug().live());
        h.ev(HostEventKind::WorkerDied("boom".into()));
        assert_not_live(&mut h, "worker died");
        let t = h.flash_text();
        assert!(t.contains("no longer watched"), "{t}");
    }

    #[test]
    fn this_machines_first_pass_selects_its_first_session_after_a_cache() {
        for view in [None, Some(r#"{"folded":true}"#)] {
            let now = Now {
                mono: Instant::now(),
                wall_ms: WALL0,
            };
            let mut h = H {
                app: App::new(settings(), (120, 40), now),
                now,
            };
            assert!(h.app.add_remote("nugget", "me@nugget", all_work(), view));
            h.cached_work();
            h.status(three(), vec![]);
            assert_eq!(h.selected(), "alpha", "{view:?}: {:?}", h.titles());
            // later passes keep the selection
            h.select_title("beta");
            h.status(three(), vec![]);
            assert_eq!(h.selected(), "beta", "{view:?}");
        }
    }

    #[test]
    fn a_failed_preview_of_an_ended_session_there_is_asked_again() {
        let mut h = H::new(three(), vec![]);
        h.machine(all_work());
        h.state(HostState::Connected);
        let (s, g) = work();
        let mut sn = snap(&s, &g, &[]);
        let d = death_of(&s[2], crate::core::death::Cause::ExitCode, "exited");
        sn.deaths = [(s[2].id.clone(), d)].into_iter().collect();
        h.fetched_snap(sn, None);
        h.select_title("old");
        let fx = h.advance(200);
        let c = captures(&fx);
        assert_eq!(c.len(), 1, "{fx:?}");
        let c = c[0].clone();
        // a timeout: asked again (not more than once a second)
        h.preview_of(&c, Err(PreviewError::Failed("ssh run timed out".into())));
        assert!(captures(&h.advance(500)).is_empty());
        let fx = h.advance(600);
        assert_eq!(captures(&fx).len(), 1, "retried: {fx:?}");
        // "not running" (no lines were recorded): final
        h.preview_of(&c, Err(PreviewError::NotRunning));
        for _ in 0..8 {
            assert!(captures(&h.advance(500)).is_empty());
        }
        // its recorded lines: final too
        h.select_title("getaway");
        let fx = h.advance(200);
        let c = captures(&fx)[0].clone();
        h.preview_of(&c, Ok("running"));
        h.app.preview.cache.clear();
        h.app.preview.remote_asked.clear();
        h.select_title("old");
        let fx = h.advance(200);
        let c = captures(&fx)[0].clone();
        h.preview_of(&c, Ok("the end"));
        assert!(h.app.preview.cache[&SessionKey::new(nug(), "n3")].recorded);
        for _ in 0..8 {
            assert!(captures(&h.advance(500)).is_empty());
        }
    }

    #[test]
    fn a_quiet_pane_there_is_not_captured_again_with_its_clock_ahead() {
        let mut h = H::new(three(), vec![]);
        h.machine(all_work());
        h.state(HostState::Connected);
        let (s, g) = work();
        // its clock is 600 s ahead; the pane was last active 300 s ago there
        let mut sn = snap(&s, &g, &[]);
        sn.panes = Some(snapshot(&s, (WALL0 + 600_000 - 300_000) / 1000));
        h.fetched_snap(sn, Some(ClockOffset::from_ms(600_000)));
        assert_eq!(h.link().clock_s(), 600);
        h.select_title("getaway");
        let fx = h.advance(200);
        let c = captures(&fx);
        assert_eq!(c.len(), 1, "{fx:?}");
        let c = c[0].clone();
        h.preview_of(&c, Ok("quiet"));
        for _ in 0..10 {
            let fx = h.advance(500);
            assert!(captures(&fx).is_empty(), "captured again: {fx:?}");
        }
        // kept in its clock
        let e = &h.app.preview.cache[&SessionKey::new(nug(), "n1")];
        assert_eq!(e.captured_at_ms, WALL0 + 200 + 600_000);
    }

    #[test]
    fn ages_and_recent_panes_there_follow_its_clock() {
        for offset_s in [600i64, -600] {
            let mut h = H::new(vec![], vec![]);
            h.machine(all_work());
            h.state(HostState::Connected);
            let (s, g) = work();
            let there = WALL0 + offset_s * 1000;
            // last active 90 s ago there: "1m" until 120 s
            let mut sn = snap(&s, &g, &[]);
            sn.panes = Some(snapshot(&s, (there - 90_000) / 1000));
            h.fetched_snap(sn, Some(ClockOffset::from_ms(offset_s * 1000)));
            assert_eq!(h.link().clock_s(), offset_s);
            let gw = h.app.world(&nug()).unwrap().session("n1").unwrap().clone();
            assert_eq!(
                crate::core::util::format_age(
                    h.app.activity_ms(&nug(), &gw),
                    h.app.now_for(&nug())
                ),
                "1m",
                "{offset_s}"
            );
            assert_eq!(h.app.next_age_change(), Some(WALL0 + 30_000), "{offset_s}");
            // recent there (2 s ago): refreshed even with a fresh capture
            h.select_title("getaway");
            let mut sn = snap(&s, &g, &[]);
            sn.panes = Some(snapshot(&s, (there - 2_000) / 1000));
            h.fetched_snap(sn, Some(ClockOffset::from_ms(offset_s * 1000)));
            let key = SessionKey::new(nug(), "n1");
            let fx = h.advance(200);
            let c = captures(&fx)[0].clone();
            h.preview_of(&c, Ok("busy"));
            assert!(h.app.preview_needs_capture(&key), "{offset_s}: recent");
            // quiet there (300 s ago) and captured since: not refreshed
            let mut sn = snap(&s, &g, &[]);
            sn.panes = Some(snapshot(&s, (there - 300_000) / 1000));
            h.fetched_snap(sn, Some(ClockOffset::from_ms(offset_s * 1000)));
            let fx = h.advance(1_100);
            let c = captures(&fx)[0].clone();
            h.preview_of(&c, Ok("quiet"));
            assert!(!h.app.preview_needs_capture(&key), "{offset_s}: quiet");
        }
    }

    #[test]
    fn a_hung_capture_there_does_not_hold_up_this_machines_previews() {
        let mut h = H::new(three(), vec![]);
        h.machine(all_work());
        let (s, g) = work();
        h.connected(s, g);
        h.select_title("getaway");
        let fx = h.advance(200);
        assert_eq!(captures(&fx).len(), 1, "{fx:?}");
        assert_eq!(captures(&fx)[0].host, nug());
        // (no answer from nugget) this machine's session is captured
        h.select_title("alpha");
        let fx = h.advance(150);
        let c = captures(&fx);
        assert_eq!(c.len(), 1, "{fx:?}");
        assert_eq!(c[0].host, HostId::Local);
        assert_eq!(c[0].id, "a");
        // and nugget's is not asked twice while its first is out
        h.select_title("getaway");
        for _ in 0..4 {
            let fx = h.advance(500);
            assert!(
                captures(&fx).iter().all(|c| c.host != nug()),
                "a second capture there: {fx:?}"
            );
        }
    }

    #[test]
    fn enter_after_the_last_session_of_a_machine_went_never_connects() {
        let mut h = H::new(
            vec![
                sess("a", "alpha", None, Status::Idle),
                sess("b", "beta", None, Status::Idle),
            ],
            vec![],
        );
        h.machine(all_work());
        assert_eq!(h.titles(), vec!["@local", "alpha", "beta", "@nugget"]);
        h.select_title("beta");
        // beta ends and is deleted
        h.status(vec![sess("a", "alpha", None, Status::Idle)], vec![]);
        assert_eq!(h.selected(), "alpha");
        let fx = h.code(KeyCode::Enter);
        assert!(
            !sends(&fx).iter().any(|(_, c)| **c == HostCmd::Connect),
            "{fx:?}"
        );
        // the same for nugget's last session (this machine's row is above)
        let mut h = H::new(three(), vec![]);
        h.machine(GroupSelection::All);
        assert!(h.app.add_remote("zulu", "zulu", GroupSelection::All, None));
        let (s, g) = work();
        h.connected(s.clone(), g.clone());
        h.select_title("old");
        h.fetched(s[..2].to_vec(), g);
        assert_eq!(h.selected(), "builder", "{:?}", h.titles());
    }

    #[test]
    fn the_picker_keeps_and_sends_the_names_as_the_file_holds_them() {
        let mut h = H::new(three(), vec![]);
        h.machine(all_work());
        let (s, g) = work();
        h.state(HostState::Connected);
        // (a hostile machine: names with outer spaces, twice)
        h.fetched_with(s, g, None, &[" play ", "play"]);
        h.select_host();
        h.key('p');
        h.code(KeyCode::Down);
        h.code(KeyCode::Down);
        h.key(' ');
        h.code(KeyCode::Down);
        h.key(' ');
        let fx = h.code(KeyCode::Enter);
        let want = GroupSelection::Groups(vec!["work".into(), "play".into()]);
        let saves = group_saves(&fx);
        assert_eq!(saves.len(), 1, "{fx:?}");
        assert_eq!(saves[0].2, &want);
        let req = saves[0].0;
        let fx = h.app.update(
            Msg::HostGroupsSaved {
                req,
                host: "nugget".into(),
                groups: saves[0].2.clone(),
                result: Ok("x".into()),
            },
            h.now,
        );
        assert!(sends(&fx).contains(&("nugget", &HostCmd::SetGroups(want.clone()))));
        assert_eq!(h.link().groups, want);
    }

    #[test]
    fn an_attach_there_asks_for_a_fresh_answer_whatever_its_end() {
        let mut h = H::new(three(), vec![]);
        h.machine(all_work());
        let (s, g) = work();
        h.connected(s, g);
        for result in [Ok(()), Err("it is not running".to_string())] {
            let fx = h.app.update(
                Msg::attach_done(SessionKey::new(nug(), "n1"), result.clone()),
                h.now,
            );
            assert!(
                sends(&fx).contains(&("nugget", &HostCmd::Refresh)),
                "{result:?}: {fx:?}"
            );
        }
        // this machine's: no machine is asked
        let fx = h
            .app
            .update(Msg::attach_done(SessionKey::local("a"), Ok(())), h.now);
        assert!(sends(&fx).is_empty(), "{fx:?}");
    }

    // ----- the picker at its edges ------------------------------------------------

    /// Nugget connected with `groups` chosen, these groups there (no
    /// sessions shown), the picker opened with `p`.
    fn picker_on(groups: GroupSelection, there: &[&str]) -> H {
        let mut h = H::new(three(), vec![]);
        h.machine(groups);
        h.state(HostState::Connected);
        h.fetched_with(vec![], vec![], None, there);
        if matches!(h.app.mode, Mode::Dialog(Dialog::Groups(_))) {
            h.code(KeyCode::Esc);
        }
        h.select_host();
        h.key('p');
        h.picker();
        h
    }

    fn saved_by_enter(h: &mut H) -> Option<GroupSelection> {
        let fx = h.code(KeyCode::Enter);
        let s = group_saves(&fx);
        assert!(s.len() <= 1, "{fx:?}");
        s.first().map(|(_, _, g)| (*g).clone())
    }

    #[test]
    fn a_picker_without_groups_has_only_the_all_line() {
        let mut h = picker_on(GroupSelection::Groups(vec![]), &[]);
        assert!(h.picker().lines.is_empty());
        for k in [KeyCode::Down, KeyCode::End, KeyCode::Up] {
            h.code(k);
            assert_eq!(h.picker().selected, 0, "{k:?}");
        }
        assert!(!h.picker().ticked(0) && !h.picker().ticked(1));
        h.key(' ');
        assert_eq!(saved_by_enter(&mut h), Some(GroupSelection::All));
        // all on and off again: no group at all, as before: nothing to save
        let mut h = picker_on(GroupSelection::Groups(vec![]), &[]);
        h.key(' ');
        h.key(' ');
        assert_eq!(h.picker().selection(), GroupSelection::Groups(vec![]));
        assert_eq!(saved_by_enter(&mut h), None);
        assert_eq!(h.app.mode, Mode::Normal);
    }

    #[test]
    fn all_unticked_then_a_failed_save_keeps_every_group_ticked_for_the_next_enter() {
        let mut h = picker_on(GroupSelection::All, &["a", "b"]);
        h.key(' ');
        let ab = GroupSelection::Groups(vec!["a".into(), "b".into()]);
        let fx = h.code(KeyCode::Enter);
        let (req, _, groups) = group_saves(&fx)[0];
        assert_eq!(groups, &ab);
        h.app.update(
            Msg::HostGroupsSaved {
                req,
                host: "nugget".into(),
                groups: ab.clone(),
                result: Err("read-only".into()),
            },
            h.now,
        );
        // on the saved "all" again: off, what was shown (every group) ticked
        let p = h.picker();
        assert!(p.error.as_deref().unwrap().contains("read-only"));
        assert!(!p.all && p.lines.iter().all(|l| l.checked), "{p:?}");
        assert_eq!(h.link().groups, GroupSelection::All);
        assert_eq!(saved_by_enter(&mut h), Some(ab));
    }

    #[test]
    fn a_picker_with_one_group_ticks_and_unticks_it() {
        let mut h = picker_on(GroupSelection::Groups(vec![]), &["solo"]);
        h.code(KeyCode::Down);
        h.code(KeyCode::Down);
        assert_eq!(h.picker().selected, 1);
        h.key(' ');
        assert_eq!(saved_by_enter(&mut h), Some(all_solo()));
        let mut h = picker_on(all_solo(), &["solo"]);
        h.code(KeyCode::End);
        h.key(' ');
        assert_eq!(saved_by_enter(&mut h), Some(GroupSelection::Groups(vec![])));
    }

    fn all_solo() -> GroupSelection {
        GroupSelection::Groups(vec!["solo".into()])
    }

    #[test]
    fn a_picker_with_more_groups_than_fit_moves_to_both_ends() {
        let names: Vec<String> = (0..60).map(|i| format!("g{i:02}")).collect();
        let there: Vec<&str> = names.iter().map(String::as_str).collect();
        let mut h = picker_on(GroupSelection::Groups(vec![]), &there);
        assert_eq!(h.picker().lines.len(), 60);
        h.code(KeyCode::End);
        assert_eq!(h.picker().selected, 60);
        h.code(KeyCode::Down);
        h.ctrl('n');
        assert_eq!(h.picker().selected, 60);
        h.key(' ');
        assert_eq!(
            saved_by_enter(&mut h),
            Some(GroupSelection::Groups(vec!["g59".into()]))
        );
        let mut h = picker_on(GroupSelection::Groups(vec![]), &there);
        h.ctrl('p');
        h.code(KeyCode::Up);
        assert_eq!(h.picker().selected, 0);
        for _ in 0..30 {
            h.key('j');
        }
        h.key('k');
        assert_eq!(h.picker().selected, 29);
        h.key('g');
        assert_eq!(h.picker().selected, 0);
    }

    #[test]
    fn every_group_ticked_one_by_one_is_a_list_and_none_ticked_is_an_empty_one() {
        let mut h = picker_on(GroupSelection::Groups(vec![]), &["a", "b", "c"]);
        for _ in 0..3 {
            h.code(KeyCode::Down);
            h.key(' ');
        }
        assert!((0..=3).all(|i| i == 0 || h.picker().ticked(i)));
        assert!(!h.picker().all);
        // (not "all groups, also new ones": a new group stays hidden)
        let abc = GroupSelection::Groups(vec!["a".into(), "b".into(), "c".into()]);
        assert_eq!(saved_by_enter(&mut h), Some(abc.clone()));
        let mut h = picker_on(abc, &["a", "b", "c"]);
        for _ in 0..3 {
            h.code(KeyCode::Down);
            h.key(' ');
        }
        assert!((0..=3).all(|i| !h.picker().ticked(i)));
        assert_eq!(saved_by_enter(&mut h), Some(GroupSelection::Groups(vec![])));
    }

    #[test]
    fn the_open_picker_keeps_its_lines_when_the_groups_there_change() {
        let mut h = picker_on(all_work(), &["work", "play"]);
        h.code(KeyCode::End);
        h.key(' ');
        // an answer meanwhile: "play" went, "zeta" came
        h.fetched_with(vec![], vec![], None, &["work", "zeta"]);
        let names: Vec<&str> = h.picker().lines.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(names, vec!["work", "play"]);
        // what the user ticked is saved; the group that went is then shown
        // as missing, so it can be unticked
        let want = GroupSelection::Groups(vec!["work".into(), "play".into()]);
        let fx = h.code(KeyCode::Enter);
        let req = group_saves(&fx)[0].0;
        assert_eq!(group_saves(&fx)[0].2, &want);
        h.app.update(
            Msg::HostGroupsSaved {
                req,
                host: "nugget".into(),
                groups: want.clone(),
                result: Ok("config.toml".into()),
            },
            h.now,
        );
        assert_eq!(h.link().missing_groups(), vec!["play".to_string()]);
        h.key('p');
        let play = h.picker().lines.iter().find(|l| l.name == "play").unwrap();
        assert!(play.checked && !play.exists);
        assert!(
            h.picker()
                .lines
                .iter()
                .any(|l| l.name == "zeta" && !l.checked)
        );
    }

    // ----- names at their edges -------------------------------------------------

    #[test]
    fn machine_names_at_their_edges() {
        let mut h = H::new(three(), vec![]);
        // empty, or this machine's name in any case: refused, nothing changes
        for bad in ["", "local", "LOCAL", "Local"] {
            assert!(
                !h.app.add_remote(bad, "x", GroupSelection::All, None),
                "{bad:?}"
            );
        }
        assert!(!h.app.hosts_shown());
        assert_eq!(h.titles(), vec!["alpha", "beta", "gamma"]);
        let long = "m".repeat(32);
        let wide = "数据机-ü";
        for name in [long.as_str(), wide] {
            assert!(h.app.add_remote(name, name, GroupSelection::All, None));
            assert!(
                !h.app
                    .add_remote(name, "again", GroupSelection::Nothing, None)
            );
        }
        // this machine first, then by name (bytes: the wide one last)
        let hosts: Vec<String> = h
            .app
            .rows
            .iter()
            .filter_map(|r| match r {
                Row::Host { host, .. } => Some(host.to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(
            hosts,
            vec!["local".to_string(), long.clone(), wide.to_string()]
        );
        for name in [long.as_str(), wide] {
            let host = HostId::remote(name);
            h.select_row(|r| matches!(r, Row::Host { host: x, .. } if *x == host));
            let fx = h.key('C');
            assert!(
                sends(&fx).contains(&(name, &HostCmd::Connect)),
                "{name}: {fx:?}"
            );
            assert_eq!(h.flash_text(), format!("connecting {name}…"));
            assert_eq!(command_on(&host, "ls"), format!("agent-swarm -H {name} ls"));
            assert_eq!(view_key(name), format!("tui.host.{name}"));
            // its stored folds come back under its own name
            let fx = h.key('h');
            let v = views(&fx);
            assert_eq!(v.len(), 1, "{fx:?}");
            assert_eq!(v[0].0, view_key(name));
            assert!(parse_view(v[0].1).0);
        }
        assert!(h.app.remove_host(&HostId::remote(wide)));
        assert!(h.app.remove_host(&HostId::remote(long.as_str())));
        assert!(!h.app.hosts_shown());
        assert_eq!(h.titles(), vec!["alpha", "beta", "gamma"]);
    }

    // ----- the selection at its edges --------------------------------------------

    #[test]
    fn the_selection_with_no_rows_or_one_row_stays_in_bounds() {
        let mut h = H::new(vec![], vec![]);
        assert!(h.app.rows.is_empty());
        for k in ['j', 'k', 'G', 'g', 'h', 'l', ' ', 'x', 'd', 'p', 'C'] {
            let fx = h.key(k);
            assert!(runs(&fx).is_empty(), "{k}: {fx:?}");
            assert_eq!((h.app.selected, h.app.scroll), (0, 0), "{k}");
            h.app.mode = Mode::Normal;
        }
        assert!(runs(&h.code(KeyCode::Enter)).is_empty());
        // one machine row only (nothing there yet, nothing here)
        h.machine(GroupSelection::All);
        assert_eq!(h.titles(), vec!["@local", "@nugget"]);
        h.key('G');
        assert_eq!(h.selected(), "@nugget");
        h.key('j');
        assert_eq!(h.selected(), "@nugget");
        // one session there, the machine row of this one folded away
        h.state(HostState::Connected);
        h.fetched(vec![sess("n1", "only", None, Status::Idle)], vec![]);
        h.key('G');
        assert_eq!(h.selected(), "only");
        h.key('j');
        assert_eq!(h.selected(), "only");
        // it goes: the selection moves up onto its machine
        h.fetched(vec![], vec![]);
        assert_eq!(h.selected(), "@nugget");
        assert!(h.app.selected < h.app.rows.len());
    }

    #[test]
    fn the_last_row_removed_and_a_folded_machine_keep_the_selection_on_it() {
        let mut h = H::sized(three(), vec![], (100, 12));
        h.machine(all_work());
        let (s, g) = work();
        h.connected(s.clone(), g.clone());
        h.key('G');
        assert_eq!(h.selected(), "old");
        // the last row goes: the one before it
        h.fetched(s[..2].to_vec(), g.clone());
        assert_eq!(h.selected(), "builder");
        let len = h.app.rows.len();
        assert_eq!(h.app.selected, len - 1);
        assert!(h.app.scroll <= h.app.selected);
        // a session there selected: h folds its group onto its header and
        // goes no further; the machine row folded from there takes the
        // selection along
        h.select_row(|r| matches!(r, Row::Session { host, .. } if *host == nug()));
        h.key('h');
        assert_eq!(h.selected(), "[work]");
        h.key('h');
        assert_eq!(h.selected(), "[work]");
        assert_eq!(h.titles()[4..], ["@nugget", "+work"]);
        h.key('l');
        h.key('G');
        assert_eq!(h.selected(), "builder");
        h.select_host();
        h.key('h');
        assert_eq!(h.titles().last().unwrap(), "@nugget+");
        assert_eq!(h.selected(), "@nugget");
        assert_eq!(h.app.selected, h.app.rows.len() - 1);
        assert!(h.app.scroll <= h.app.selected);
        // the machine removed while its row is selected: this machine's last row
        h.select_host();
        assert!(h.app.remove_host(&nug()));
        assert_eq!(h.titles(), vec!["alpha", "beta", "gamma"]);
        assert_eq!(h.selected(), "gamma");
        assert!(h.app.scroll <= h.app.selected);
    }
}

// ----- the config file changed -------------------------------------------------

#[test]
fn a_changed_config_reloads_at_once_when_nothing_is_open() {
    let mut h = H::new(three(), vec![]);
    h.key('j'); // beta
    let fx = h.app.update(Msg::ConfigChanged, h.now);
    assert_eq!(fx, vec![Effect::Reload]);
    // (asked for once)
    assert!(!h.advance(10).contains(&Effect::Reload));
    // what the next app takes over
    let kept = h.app.carry();
    assert_eq!(kept.selected, Some(SessionKey::local("b")));
    let mut next = H::new(vec![], vec![]);
    next.app.restore(Carry {
        note: Some(("reloaded".into(), Level::Info)),
        ..kept
    });
    next.status(three(), vec![]);
    assert_eq!(next.selected(), "beta");
    assert_eq!(next.app.flash.as_ref().unwrap().text, "reloaded");
}

#[test]
fn a_changed_config_waits_for_an_open_filter_and_keeps_it() {
    let mut h = H::new(three(), vec![]);
    h.key('/');
    h.typ("ga");
    assert!(h.app.update(Msg::ConfigChanged, h.now).is_empty());
    assert!(!h.key('m').contains(&Effect::Reload));
    // the filter is left: now it reloads
    assert!(h.code(KeyCode::Enter).contains(&Effect::Reload));
    let kept = h.app.carry();
    assert_eq!(kept.filter, "gam");
    let mut next = H::new(vec![], vec![]);
    next.app.restore(kept);
    next.status(three(), vec![]);
    assert_eq!(next.titles(), vec!["gamma"]);
}

#[test]
fn a_quit_wins_over_a_reload() {
    let mut h = H::new(three(), vec![]);
    let fx = h.app.update(Msg::Signal(15), h.now);
    assert_eq!(fx, vec![Effect::Quit]);
    h.key('/');
    h.app.update(Msg::ConfigChanged, h.now);
    let fx = h.app.update(Msg::Signal(15), h.now);
    assert!(fx.contains(&Effect::Quit) && !fx.contains(&Effect::Reload));
}

// ----- a machine's name -----------------------------------------------------------

/// This machine with `alpha`, and `nugget` (not connected) beside it.
fn two_machines() -> H {
    let mut h = H::new(vec![sess("a", "alpha", None, Status::Idle)], vec![]);
    assert!(
        h.app
            .add_remote("nugget", "nugget", GroupSelection::All, None)
    );
    h
}

/// Clear the prompt's field and type `name`, then Enter.
fn retype(h: &mut H, name: &str) -> Vec<Effect> {
    h.ctrl('u');
    h.typ(name);
    h.code(KeyCode::Enter)
}

#[test]
fn rename_on_a_machine_row_renames_the_machine_without_a_connection() {
    let mut h = two_machines();
    h.select_row(|r| matches!(r, Row::Host { host, .. } if *host == nug()));
    assert!(h.app.offers(Cmd::Rename));
    h.key('R');
    // names that cannot be: the dialog stays and says why
    for (name, why) in [
        ("local", "reserved"),
        ("LOCAL", "reserved"),
        ("two words", "may only contain"),
        ("", "must not be empty"),
    ] {
        let fx = retype(&mut h, name);
        assert!(fx.is_empty(), "{name:?}: {fx:?}");
        let Mode::Dialog(Dialog::RenameMachine(p)) = &h.app.mode else {
            panic!("{name:?}: the dialog closed")
        };
        assert!(
            p.error.as_ref().unwrap().contains(why),
            "{name:?}: {:?}",
            p.error
        );
    }
    // unchanged: closes, nothing to do
    assert!(retype(&mut h, "nugget").is_empty());
    assert_eq!(h.app.mode, Mode::Normal);
    h.key('R');
    let fx = retype(&mut h, " cluster ");
    assert_eq!(
        fx,
        vec![Effect::RenameMachine {
            host: nug(),
            to: "cluster".into()
        }]
    );
    assert_eq!(h.app.mode, Mode::Normal);
    // the row is selected again under its new name once the TUI is back
    let mut kept = h.app.carry();
    assert_eq!(kept.host_row, Some(nug()));
    kept.host_row = Some(HostId::remote("cluster"));
    // (a TUI that starts has no status pass yet when its machines are added)
    let mut next = H {
        app: App::new(settings(), (120, 30), h.now),
        now: h.now,
    };
    next.app.restore(kept);
    assert!(
        next.app
            .add_remote("cluster", "nugget", GroupSelection::All, None)
    );
    next.status(vec![sess("a", "alpha", None, Status::Idle)], vec![]);
    assert_eq!(next.selected(), "@cluster");
    // and from then on the selection is the user's
    next.key('j');
    next.key('k');
    next.key('k');
    let on = next.selected();
    assert_ne!(on, "@cluster");
    next.status(vec![sess("a", "alpha", None, Status::Idle)], vec![]);
    assert_eq!(next.selected(), on);
}

#[test]
fn rename_on_this_machines_row_sets_its_name() {
    let mut h = two_machines();
    h.select_row(|r| matches!(r, Row::Host { host, .. } if host.is_local()));
    h.key('R');
    let Mode::Dialog(Dialog::RenameMachine(p)) = &h.app.mode else {
        panic!("rename machine expected")
    };
    assert_eq!(p.id, "local");
    // another machine's name is taken, in any case
    assert!(retype(&mut h, "Nugget").is_empty());
    let Mode::Dialog(Dialog::RenameMachine(p)) = &h.app.mode else {
        panic!("the dialog closed")
    };
    assert!(
        p.error
            .as_ref()
            .unwrap()
            .contains("already a machine named")
    );
    let fx = retype(&mut h, "laptop");
    assert_eq!(
        fx,
        vec![Effect::RenameMachine {
            host: HostId::Local,
            to: "laptop".into()
        }]
    );
    // shown under the name of `[tui] machine_name`; `local` gives it back
    h.app.settings.machine_name = "laptop".into();
    assert_eq!(h.app.label(&HostId::Local), "laptop");
    assert!(!h.app.add_remote("Laptop", "x", GroupSelection::All, None));
    h.select_row(|r| matches!(r, Row::Host { host, .. } if host.is_local()));
    h.key('R');
    let fx = retype(&mut h, "local");
    assert_eq!(
        fx,
        vec![Effect::RenameMachine {
            host: HostId::Local,
            to: "local".into()
        }]
    );
}

#[test]
fn a_machine_is_not_renamed_while_an_action_runs() {
    let mut h = two_machines();
    h.select_title("alpha");
    let fx = h.key('s');
    assert_eq!(runs(&fx).len(), 1, "{fx:?}");
    h.select_row(|r| matches!(r, Row::Host { host, .. } if *host == nug()));
    h.key('R');
    assert!(retype(&mut h, "cluster").is_empty());
    let Mode::Dialog(Dialog::RenameMachine(p)) = &h.app.mode else {
        panic!("the dialog closed")
    };
    assert!(p.error.as_ref().unwrap().contains("still running"));
}

// ----- actions on other machines (phase 3) ---------------------------------

mod phase3;

// ----- generated sequences --------------------------------------------------

mod sequences;
