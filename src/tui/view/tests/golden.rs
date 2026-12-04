//! Golden screens: every scene of [`SCENES`] is drawn with the current
//! code at each of its sizes and compared, cell for cell (symbol,
//! foreground, background, modifiers), with its dump in
//! `src/tui/view/golden/<scene>.txt`.
//!
//! The dumps were first written by the code from before the TUI's state
//! became one world per machine: with only this machine, every cell must
//! stay as it was. A test failure names the scene and size and shows the
//! first rows that differ.
//!
//! For an intended change of the drawing, rewrite the files and review
//! their diff:
//!
//! ```text
//! AGENT_SWARM_UPDATE_GOLDEN=1 cargo test --lib golden
//! ```
//!
//! Adding a scene is one line in [`SCENES`] (name, builder, sizes), then
//! the command above. Every scene is fully determined by the code: a
//! fixed clock, fixed ids and paths, no config, database, tmux or
//! environment (the version in the header is masked). All are local-only
//! but the `host_*` scenes: other machines, fed with events as their
//! workers would send them; those dumps were first written by the code
//! that brought other machines and read line by line.

use super::*;

use ratatui::buffer::CellDiffOption;

use crate::core::death::{Cause, DeathRecord};
use crate::core::recover::RecoverSummary;
use crate::tui::app::{ActionOutcome, Effect};

type Size = (u16, u16);

/// One scene: its name (the file name), how to build it at a size, and the
/// sizes it is drawn at.
type Scene = (&'static str, fn(Size) -> App, &'static [Size]);

/// The sizes most scenes are drawn at: wide, the classic terminal, narrow
/// (no preview), short.
const WIDE: Size = (120, 30);
const CLASSIC: Size = (80, 24);
const NARROW: Size = (60, 20);
const SHORT: Size = (100, 10);

#[rustfmt::skip]
const SCENES: &[Scene] = &[
    // the list
    ("main",                main,                &[WIDE, CLASSIC, NARROW, SHORT, (30, 8), (16, 4)]),
    ("main_agent_deck",     main_agent_deck,     &[WIDE, NARROW]),
    ("main_no_color",       main_no_color,       &[(100, 24)]),
    ("every_status",        every_status,        &[WIDE, CLASSIC, (50, 16)]),
    ("long_list_scrolled",  long_list_scrolled,  &[CLASSIC, (40, 12)]),
    ("folded_group",        folded_group,        &[WIDE, CLASSIC]),
    ("text_filter_editing", text_filter_editing, &[WIDE, NARROW]),
    ("text_filter_applied", text_filter_applied, &[CLASSIC]),
    ("status_filter",       status_filter,       &[WIDE, CLASSIC]),
    ("archived_listed",     archived_listed,     &[WIDE]),
    ("scoped_to_group",     scoped_to_group,     &[(100, 24)]),
    ("busy_rows",           busy_rows,           &[WIDE]),
    ("empty",               empty,               &[(100, 20), (40, 10)]),
    ("loading",             loading,             &[(100, 20)]),
    // the preview, per kind of row
    ("preview_running",     preview_running,     &[WIDE, CLASSIC, SHORT]),
    ("preview_waiting",     preview_waiting,     &[WIDE, CLASSIC]),
    ("preview_stopped",     preview_stopped,     &[(120, 40), CLASSIC]),
    ("preview_error",       preview_error,       &[(120, 40), CLASSIC]),
    ("preview_archived",    preview_archived,    &[WIDE]),
    ("preview_group",       preview_group,       &[WIDE, CLASSIC]),
    // dialogs
    ("dialog_new",          dialog_new,          &[WIDE, CLASSIC, (50, 14)]),
    ("dialog_new_child",    dialog_new_child,    &[(100, 30)]),
    ("dialog_fork",         dialog_fork,         &[WIDE, NARROW]),
    ("confirm_delete",      confirm_delete,      &[(100, 30), (50, 14)]),
    ("dialog_rename",       dialog_rename,       &[(100, 30), (50, 14)]),
    ("dialog_move",         dialog_move,         &[(100, 30)]),
    ("dialog_move_error",   dialog_move_error,   &[(100, 30)]),
    ("confirm_delete_group", confirm_delete_group, &[(100, 30)]),
    ("dialog_rename_group", dialog_rename_group, &[(100, 30)]),
    ("confirm_start_attach", confirm_start_attach, &[(100, 30), (50, 14)]),
    ("confirm_recover",     confirm_recover,     &[(100, 30)]),
    // full screens
    ("keys",                keys_screen,         &[(120, 40), CLASSIC, (40, 12)]),
    ("keys_capture",        keys_capture,        &[CLASSIC]),
    ("notify",              notify_screen,       &[CLASSIC, (40, 12)]),
    ("notify_changed",      notify_changed,      &[CLASSIC]),
    // indicators and messages
    ("recover_banner",      recover_banner,      &[WIDE, (120, 12), NARROW]),
    ("tmux_no_server",      tmux_no_server,      &[(100, 20)]),
    ("tmux_error",          tmux_error,          &[(100, 20), NARROW]),
    ("pass_failed",         pass_failed,         &[(100, 20)]),
    ("flash_info",          flash_info,          &[(100, 20)]),
    ("flash_error",         flash_error,         &[(100, 20), (40, 10)]),
    // other machines
    ("host_connected",      host_connected,      &[WIDE, CLASSIC, NARROW, (30, 8)]),
    ("host_lost",           host_lost,           &[WIDE, CLASSIC]),
    ("host_failed_details", host_failed_details, &[WIDE, CLASSIC]),
    ("host_picker",         host_picker,         &[(100, 30), (50, 14)]),
];

/// Scenes known to draw differently from their golden file, with the
/// reason. They are drawn and compared, and the test passes while they
/// differ; once one matches again the test fails until it is removed here.
const KNOWN_DIFFERENCES: &[(&str, &str)] = &[];

const UPDATE_VAR: &str = "AGENT_SWARM_UPDATE_GOLDEN";

// ----- scenes ---------------------------------------------------------------------

fn main(size: Size) -> App {
    sample_app(size)
}

fn main_agent_deck(size: Size) -> App {
    let mut app = sample_app(size);
    app.settings.theme = Theme::AgentDeck;
    app
}

fn main_no_color(size: Size) -> App {
    let mut app = preview_running(size);
    app.settings.no_color = true;
    app
}

/// Every status, a child and a grandchild, three groups and an ungrouped
/// session; the starting one selected.
fn every_status(size: Size) -> App {
    let mut s = vec![
        sess("s1", "booting", Some("infra"), Status::Starting),
        sess("s2", "getaway", Some("infra"), Status::Running),
        sess("s3", "getaway-review", Some("infra"), Status::Waiting),
        sess("s4", "getaway-review-fix", Some("infra"), Status::Error),
        sess("s5", "resting", Some("infra"), Status::Idle),
        sess("s6", "notes", Some("personal"), Status::Stopped),
        sess("s7", "scratch", None, Status::Idle),
        sess(
            "s8",
            "empty group's neighbour",
            Some("work"),
            Status::Running,
        ),
    ];
    s[2].parent_id = Some("s2".into());
    s[3].parent_id = Some("s3".into());
    s[4].parent_id = Some("s2".into());
    s[2].status_detail = Some("permission_prompt".into());
    s[3].status_detail = Some("api error: overloaded".into());
    for x in &mut s {
        x.status_updated_at = WALL0 - 3_600_000;
    }
    let groups = vec![
        group("infra"),
        group("personal"),
        group("work"),
        group("unused"),
    ];
    select_title(app_with(s, groups, size), "booting")
}

/// More sessions than rows, the selection near the end.
fn long_list_scrolled(size: Size) -> App {
    let statuses = [
        Status::Running,
        Status::Waiting,
        Status::Idle,
        Status::Stopped,
        Status::Error,
    ];
    let s: Vec<Session> = (0..30)
        .map(|i| {
            let mut x = sess(
                &format!("l{i:02}"),
                &format!("task-{i:02}"),
                Some(if i < 15 { "alpha" } else { "beta" }),
                statuses[i % statuses.len()],
            );
            x.status_updated_at = WALL0 - 60_000 * i64::try_from(i).unwrap();
            x
        })
        .collect();
    select_title(
        app_with(s, vec![group("alpha"), group("beta")], size),
        "task-26",
    )
}

fn select_group(mut app: App, name: Option<&str>) -> App {
    app.selected = app
        .rows
        .iter()
        .position(|r| matches!(r, Row::Group { name: n, .. } if n.as_deref() == name))
        .unwrap();
    app.update(Msg::Tick, now());
    app
}

fn folded_group(size: Size) -> App {
    let mut app = select_group(sample_app(size), Some("work"));
    key(&mut app, KeyCode::Char(' '));
    app
}

fn text_filter_editing(size: Size) -> App {
    let mut app = sample_app(size);
    key(&mut app, KeyCode::Char('/'));
    for c in "api".chars() {
        key(&mut app, KeyCode::Char(c));
    }
    app
}

fn text_filter_applied(size: Size) -> App {
    let mut app = text_filter_editing(size);
    key(&mut app, KeyCode::Enter);
    app
}

/// Tab: the waiting ones.
fn status_filter(size: Size) -> App {
    let mut app = sample_app(size);
    key(&mut app, KeyCode::Tab);
    app
}

fn with_archived_docs() -> (Vec<Session>, Vec<Group>) {
    let (mut s, g) = sample_sessions();
    s[4].archived_at = Some(WALL0 - 1_000);
    (s, g)
}

fn archived_listed(size: Size) -> App {
    let (s, g) = with_archived_docs();
    let mut app = app_with(s, g, size);
    key(&mut app, KeyCode::Char('A'));
    app.flash = None;
    app
}

/// `-g work`.
fn scoped_to_group(size: Size) -> App {
    let (s, g) = sample_sessions();
    let mut settings = settings();
    settings.scope_group = Some("work".into());
    let mut app = App::new(settings, size, now());
    app.update(
        Msg::Status(Box::new(StatusUpdate {
            sessions: Some(s),
            groups: Some(g),
            snapshot: Some(TmuxSnapshot {
                server_running: true,
                taken_at_ms: WALL0,
                sessions: [("as-a1".to_string(), pane("as-a1"))].into_iter().collect(),
                server_start: None,
                server_pid: None,
            }),
            elapsed: Duration::from_millis(3),
            ..StatusUpdate::default()
        })),
        now(),
    );
    app
}

/// Actions in flight on two rows, one of them selected.
fn busy_rows(size: Size) -> App {
    let mut app = select_title(sample_app(size), "api");
    app.pending.insert("a1".into(), "stopping".into());
    app.pending.insert("a5".into(), "starting".into());
    app
}

fn empty(size: Size) -> App {
    app_with(vec![], vec![], size)
}

fn loading(size: Size) -> App {
    App::new(settings(), size, now())
}

fn preview(app: &mut App, id: &str, text: &str, recorded: bool) {
    app.update(
        Msg::Preview(Box::new(PreviewUpdate {
            id: id.into(),
            result: Ok(crate::tui::ansi::parse(text)),
            activity: 0,
            captured_at_ms: WALL0,
            lines: 20,
            recorded,
        })),
        now(),
    );
}

fn preview_running(size: Size) -> App {
    let mut app = select_title(sample_app(size), "api");
    preview(
        &mut app,
        "a1",
        "\u{1b}[32m> working on it\u{1b}[0m\n\u{1b}[1;34mRead\u{1b}[0m src/main.rs\n\
         \u{1b}[7m reversed \u{1b}[0m and \u{1b}[38;5;208mindexed\u{1b}[0m and \
         \u{1b}[38;2;10;200;30mrgb\u{1b}[0m\nline four",
        false,
    );
    app
}

fn preview_waiting(size: Size) -> App {
    let mut app = select_title(sample_app(size), "api-tests");
    preview(&mut app, "a2", "Done. All 42 tests pass.\n> ", false);
    app
}

/// Stopped after the server exited, with a conversation it resumes, a
/// recorded tail and the recover banner.
fn preview_stopped(size: Size) -> App {
    let (mut s, g) = sample_sessions();
    s[4].tool_session_id = Some("3f2a9c1e-0000-4000-8000-000000000000".into());
    s[4].tool_resumable = true;
    s[4].launch_gen = 2;
    s[4].desired_running = true;
    let d = DeathRecord {
        id: 1,
        session_id: "a5".into(),
        launch_gen: 2,
        cause: Cause::ServerGone,
        exit_status: None,
        exit_signal: None,
        started_at: None,
        died_at: None,
        detected_at: WALL0 - 60_000,
        uptime_ms: None,
        fast: false,
        summary: "tmux server exited".into(),
        tail: None,
        unit: None,
        server_unit: None,
    };
    let mut app = with_deaths(s, g, size, [("a5", d)], 1);
    app = select_title(app, "docs");
    preview(&mut app, "a5", "final words\nbye", true);
    app
}

/// Ended with an error: a reason from the hook, the exit recorded with its
/// status and tail.
fn preview_error(size: Size) -> App {
    let (mut s, g) = sample_sessions();
    s[3].status_detail = Some("api error: overloaded".into());
    s[3].launch_gen = 1;
    s[3].tool_session_id = Some("0a1b2c3d-1111-4222-8333-444455556666".into());
    s[3].tool_resumable = true;
    let d = DeathRecord {
        id: 2,
        session_id: "a4".into(),
        launch_gen: 1,
        cause: Cause::ExitCode,
        exit_status: Some(1),
        exit_signal: None,
        started_at: Some(WALL0 - 600_000),
        died_at: Some(WALL0 - 120_000),
        detected_at: WALL0 - 119_000,
        uptime_ms: Some(480_000),
        fast: false,
        summary: "exited with status 1".into(),
        tail: Some("API Error: overloaded\nexiting".into()),
        unit: None,
        server_unit: None,
    };
    let mut app = with_deaths(s, g, size, [("a4", d)], 0);
    app = select_title(app, "日本語のタイトルはとても長いです本当に長い");
    preview(&mut app, "a4", "API Error: overloaded\nexiting", true);
    app
}

fn with_deaths<const N: usize>(
    s: Vec<Session>,
    g: Vec<Group>,
    size: Size,
    deaths: [(&str, DeathRecord); N],
    recover: usize,
) -> App {
    let mut app = app_with(s.clone(), g.clone(), size);
    app.update(
        Msg::Status(Box::new(StatusUpdate {
            sessions: Some(s),
            groups: Some(g),
            snapshot: None,
            tmux_error: None,
            error: None,
            elapsed: Duration::from_millis(1),
            deaths: Some(
                deaths
                    .into_iter()
                    .map(|(id, d)| (id.to_string(), d))
                    .collect(),
            ),
            recover: (recover > 0).then_some(RecoverSummary {
                count: recover,
                after_server_exit: true,
            }),
        })),
        now(),
    );
    app
}

fn preview_archived(size: Size) -> App {
    select_title(archived_listed(size), "docs")
}

fn preview_group(size: Size) -> App {
    select_group(sample_app(size), Some("work"))
}

fn opened(mut app: App, c: char) -> App {
    key(&mut app, KeyCode::Char(c));
    app
}

fn dialog_new(size: Size) -> App {
    opened(sample_app(size), 'n')
}

fn dialog_new_child(size: Size) -> App {
    opened(sample_app(size), 'c')
}

fn dialog_fork(size: Size) -> App {
    let (s, g) = sample_with_conversation();
    opened(select_title(app_with(s, g, size), "api"), 'F')
}

fn confirm_delete(size: Size) -> App {
    opened(sample_app(size), 'd')
}

fn dialog_rename(size: Size) -> App {
    opened(sample_app(size), 'R')
}

fn dialog_move(size: Size) -> App {
    opened(sample_app(size), 'm')
}

/// The move dialog after the action failed with a long error.
fn dialog_move_error(size: Size) -> App {
    let mut app = opened(sample_app(size), 'm');
    key(&mut app, KeyCode::Char('x'));
    let fx = app.update(
        Msg::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        now(),
    );
    let req = fx
        .iter()
        .find_map(|e| match e {
            Effect::Run(r) => Some(r.req),
            _ => None,
        })
        .unwrap();
    app.update(
        Msg::ActionDone(ActionOutcome {
            req,
            result: Err(
                "cannot move 'shell': a session titled 'shell' already exists in \
                         group 'a-rather-long-group-name'; rename one of them first"
                    .into(),
            ),
        }),
        now(),
    );
    app
}

fn confirm_delete_group(size: Size) -> App {
    opened(select_group(sample_app(size), Some("work")), 'd')
}

fn dialog_rename_group(size: Size) -> App {
    opened(select_group(sample_app(size), Some("work")), 'R')
}

fn confirm_start_attach(size: Size) -> App {
    let mut app = select_title(sample_app(size), "docs");
    key(&mut app, KeyCode::Enter);
    app
}

fn confirm_recover(size: Size) -> App {
    opened(recover_banner(size), 'v')
}

fn keys_screen(size: Size) -> App {
    opened(sample_app(size), '?')
}

/// The keybinding screen waiting for a key for "Go to the top".
fn keys_capture(size: Size) -> App {
    let mut app = keys_screen(size);
    key(&mut app, KeyCode::Down);
    key(&mut app, KeyCode::Down);
    key(&mut app, KeyCode::Enter);
    app
}

fn notify_screen(size: Size) -> App {
    opened(sample_app(size), 'N')
}

fn notify_changed(size: Size) -> App {
    let mut app = notify_screen(size);
    key(&mut app, KeyCode::Right);
    key(&mut app, KeyCode::Down);
    app
}

/// One session to recover after the server exited (docs, stopped).
fn recover_banner(size: Size) -> App {
    let (mut s, g) = sample_sessions();
    s[4].launch_gen = 2;
    s[4].desired_running = true;
    let d = DeathRecord {
        id: 1,
        session_id: "a5".into(),
        launch_gen: 2,
        cause: Cause::ServerGone,
        exit_status: None,
        exit_signal: None,
        started_at: None,
        died_at: None,
        detected_at: WALL0 - 60_000,
        uptime_ms: None,
        fast: false,
        summary: "tmux server exited".into(),
        tail: None,
        unit: None,
        server_unit: None,
    };
    with_deaths(s, g, size, [("a5", d)], 1)
}

fn tmux_no_server(size: Size) -> App {
    let (s, g) = sample_sessions();
    let mut app = App::new(settings(), size, now());
    app.update(
        Msg::Status(Box::new(StatusUpdate {
            sessions: Some(s),
            groups: Some(g),
            snapshot: Some(TmuxSnapshot {
                server_running: false,
                ..TmuxSnapshot::default()
            }),
            elapsed: Duration::from_millis(1),
            ..StatusUpdate::default()
        })),
        now(),
    );
    app
}

fn tmux_error(size: Size) -> App {
    let (s, g) = sample_sessions();
    let mut app = sample_app(size);
    app.update(
        Msg::Status(Box::new(StatusUpdate {
            sessions: Some(s),
            groups: Some(g),
            snapshot: None,
            tmux_error: Some("tmux list-panes timed out after 5000 ms (killed)".into()),
            elapsed: Duration::from_millis(5000),
            ..StatusUpdate::default()
        })),
        now(),
    );
    app
}

fn pass_failed(size: Size) -> App {
    let mut app = sample_app(size);
    app.update(
        Msg::Status(Box::new(StatusUpdate {
            error: Some("status pass failed: database is locked".into()),
            elapsed: Duration::from_millis(7),
            ..StatusUpdate::default()
        })),
        now(),
    );
    app
}

/// `v` with nothing to recover.
fn flash_info(size: Size) -> App {
    opened(sample_app(size), 'v')
}

/// Stopping `api` failed.
fn flash_error(size: Size) -> App {
    let mut app = select_title(sample_app(size), "api");
    let fx = app.update(
        Msg::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE)),
        now(),
    );
    let req = fx
        .iter()
        .find_map(|e| match e {
            Effect::Run(r) => Some(r.req),
            _ => None,
        })
        .unwrap();
    app.update(
        Msg::ActionDone(ActionOutcome {
            req,
            result: Err("tmux: can't find session: as-a1".into()),
        }),
        now(),
    );
    app
}

// ----- other machines -------------------------------------------------------------

fn host_ev(app: &mut App, name: &str, kind: crate::core::hosts::HostEventKind) {
    app.update(
        Msg::host_event(crate::core::hosts::HostEvent {
            host: name.into(),
            kind,
        }),
        now(),
    );
}

/// An answer of another machine: these sessions and groups (each group
/// there with one session, one archived group more).
fn host_snapshot(sessions: &[Session], groups: &[&str]) -> crate::core::api::Snapshot {
    use crate::core::api::{GroupCount, Snapshot};
    Snapshot {
        all_groups: groups
            .iter()
            .map(|g| GroupCount {
                name: (*g).to_string(),
                sessions: 1,
                archived: 0,
            })
            .chain([GroupCount {
                name: "old".into(),
                sessions: 0,
                archived: 3,
            }])
            .collect(),
        groups: groups.iter().map(|g| group(g)).collect(),
        sessions: sessions.to_vec(),
        panes: Some(TmuxSnapshot {
            server_running: true,
            taken_at_ms: WALL0,
            sessions: sessions
                .iter()
                .filter(|s| s.status.is_live())
                .map(|s| (s.tmux_session.clone(), pane(&s.tmux_session)))
                .collect::<HashMap<_, _>>(),
            server_start: None,
            server_pid: None,
        }),
        ..Snapshot::default()
    }
}

/// Machine `name`'s rows selected: its own row.
fn select_host(mut app: App, name: &str) -> App {
    app.selected = app
        .rows
        .iter()
        .position(|r| matches!(r, Row::Host { host, .. } if host.label() == name))
        .unwrap();
    app.update(Msg::Tick, now());
    app
}

/// nugget connected, two groups chosen (herald: running and stopped,
/// infra: waiting); its row selected.
fn host_connected(size: Size) -> App {
    use crate::core::api::GroupSelection;
    use crate::core::hosts::{Fetched, HostEventKind, HostState};
    let mut app = sample_app(size);
    let chosen = GroupSelection::Groups(vec!["herald".into(), "infra".into()]);
    app.add_remote("nugget", "me@nugget", chosen.clone(), None);
    host_ev(
        &mut app,
        "nugget",
        HostEventKind::State(HostState::Connected),
    );
    let s = vec![
        sess("n1", "getaway", Some("herald"), Status::Running),
        sess("n2", "cold", Some("herald"), Status::Stopped),
        sess("n3", "build", Some("infra"), Status::Waiting),
    ];
    let mut sn = host_snapshot(&s, &["herald", "infra"]);
    sn.host.hostname = "nug.lan".into();
    let f = Fetched {
        snapshot: sn,
        groups: chosen,
        call: Duration::from_millis(30),
        rtt: Duration::from_millis(12),
        clock: None,
        received_ms: WALL0 - 3000,
    };
    host_ev(&mut app, "nugget", HostEventKind::Snapshot(Box::new(f)));
    app.flash = None;
    select_host(app, "nugget")
}

/// uplink lost, its rows from the cache of 4 minutes ago (dimmed); its
/// row selected.
fn host_lost(size: Size) -> App {
    use crate::core::api::GroupSelection;
    use crate::core::hosts::{Cached, HostEventKind, HostState};
    let mut app = sample_app(size);
    app.add_remote("uplink", "uplink", GroupSelection::All, None);
    let s = vec![
        sess("u1", "simulation", Some("hpc"), Status::Running),
        sess("u2", "notes", None, Status::Idle),
    ];
    host_ev(
        &mut app,
        "uplink",
        HostEventKind::Cached(Box::new(Cached {
            snapshot: host_snapshot(&s, &["hpc"]),
            saved_ms: WALL0 - 240_000,
            age: Duration::from_secs(240),
            clock: None,
        })),
    );
    host_ev(&mut app, "uplink", HostEventKind::State(HostState::Lost));
    app.flash = None;
    select_host(app, "uplink")
}

/// edge failed to log in (a long reason); its row selected.
fn host_failed_details(size: Size) -> App {
    use crate::core::api::GroupSelection;
    use crate::core::hosts::{Failure, HostEventKind, HostState, Problem};
    let mut app = sample_app(size);
    app.add_remote(
        "edge",
        "admin@edge.example.org",
        GroupSelection::Groups(vec!["web".into()]),
        None,
    );
    host_ev(
        &mut app,
        "edge",
        HostEventKind::State(HostState::Failed(Failure {
            problem: Problem::LoginFailed,
            detail: "admin@edge.example.org: Permission denied (publickey,password); \
                     the key was not accepted"
                .into(),
            connection_open: false,
        })),
    );
    app.flash = None;
    select_host(app, "edge")
}

/// nugget connected for the first time, nothing chosen yet: the picker
/// opened by itself, "herald" ticked, the selection on "infra".
fn host_picker(size: Size) -> App {
    use crate::core::api::GroupSelection;
    use crate::core::hosts::{Fetched, HostEventKind, HostState};
    let mut app = sample_app(size);
    app.add_remote("nugget", "nugget", GroupSelection::Nothing, None);
    host_ev(
        &mut app,
        "nugget",
        HostEventKind::State(HostState::Connected),
    );
    // (nothing chosen: no group or session is sent, only what is there)
    let mut sn = host_snapshot(&[], &["herald", "infra", "日本語"]);
    sn.groups.clear();
    let f = Fetched {
        snapshot: sn,
        groups: GroupSelection::Nothing,
        call: Duration::ZERO,
        rtt: Duration::from_millis(12),
        clock: None,
        received_ms: WALL0,
    };
    host_ev(&mut app, "nugget", HostEventKind::Snapshot(Box::new(f)));
    key(&mut app, KeyCode::Down);
    key(&mut app, KeyCode::Char(' '));
    key(&mut app, KeyCode::Down);
    app
}

// ----- the dump -------------------------------------------------------------------

const VERSION: &str = concat!("v", env!("CARGO_PKG_VERSION"));

/// The version as it stands in the dumps: as wide, so a release that keeps
/// its width keeps them.
fn masked_version() -> String {
    format!("v{}", "#".repeat(VERSION.len() - 1))
}

/// `line` with the version masked: the header's "v1.2.3", and the bare
/// "1.2.3" another machine's preview shows for its agent-swarm.
fn mask_version(line: &str) -> String {
    let bare = &VERSION[1..];
    line.replace(VERSION, &masked_version())
        .replace(bare, &"#".repeat(bare.len()))
}

/// A colour by its name (`Cyan`, `Rgb(26,27,38)`, `Indexed(208)`), `-` for
/// the terminal's own.
fn color(c: Color) -> String {
    if c == Color::Reset {
        return "-".into();
    }
    format!("{c:?}").replace(", ", ",")
}

/// A cell's style: `fg/bg` (`-`: the terminal's), then `+MODIFIER`s, then
/// `_colour` for a coloured underline.
fn style_key(c: &ratatui::buffer::Cell) -> String {
    let mut s = format!("{}/{}", color(c.fg), color(c.bg));
    for (name, _) in c.modifier.iter_names() {
        s.push('+');
        s.push_str(name);
    }
    if c.underline_color != Color::Reset {
        s.push('_');
        s.push_str(&color(c.underline_color));
    }
    s
}

/// Every cell of `buf` as text: a header line, the rows between `|`s, then
/// per row the runs of cells not in the default style (`x0-x1 style`,
/// columns from 0, `-` for a row all in the default), then any cell the
/// rows cannot show (the cell after a wide character not blank, a
/// cell with a diff option, an empty symbol: it takes no place in its
/// row).
fn dump(buf: &Buffer) -> String {
    let area = buf.area;
    let mut out = format!("== {}x{}\n", area.width, area.height);
    let mut hidden = Vec::new();
    for y in 0..area.height {
        let mut line = String::new();
        let mut cont = 0;
        for x in 0..area.width {
            let c = &buf[(x, y)];
            let sym = c.symbol();
            if c.diff_option != CellDiffOption::None {
                hidden.push(format!("{y:>3} {x:>3} {:?}", c.diff_option));
            }
            if cont > 0 {
                cont -= 1;
                if sym != " " {
                    hidden.push(format!("{y:>3} {x:>3} {sym:?} under a wide character"));
                }
                continue;
            }
            if sym.is_empty() {
                hidden.push(format!("{y:>3} {x:>3} empty"));
            }
            cont = width(sym).saturating_sub(1);
            line.push_str(sym);
        }
        let line = mask_version(&line);
        out.push_str(&format!("{y:>3} |{line}|\n"));
    }
    out.push_str("-- styles\n");
    for y in 0..area.height {
        let mut runs = Vec::new();
        let mut x = 0;
        while x < area.width {
            let k = style_key(&buf[(x, y)]);
            let mut end = x;
            while end + 1 < area.width && style_key(&buf[(end + 1, y)]) == k {
                end += 1;
            }
            if k != "-/-" {
                runs.push(if end == x {
                    format!("{x} {k}")
                } else {
                    format!("{x}-{end} {k}")
                });
            }
            x = end + 1;
        }
        let runs = if runs.is_empty() {
            "-".to_string()
        } else {
            runs.join("  ")
        };
        out.push_str(&format!("{y:>3} {runs}\n"));
    }
    if !hidden.is_empty() {
        out.push_str("-- hidden\n");
        for h in hidden {
            out.push_str(&h);
            out.push('\n');
        }
    }
    out
}

fn draw_scene(build: fn(Size) -> App, (w, h): Size) -> String {
    dump(&draw(&build((w, h)), w, h))
}

/// The dump of a whole scene: a line naming it, then a section per size.
fn scene_dump(name: &str, build: fn(Size) -> App, sizes: &[Size]) -> String {
    let mut out = format!("# scene {name} (src/tui/view/tests/golden.rs)\n");
    for &size in sizes {
        out.push_str(&draw_scene(build, size));
    }
    out
}

/// The sections of a scene's dump, by their `== WxH` line.
fn sections(dump: &str) -> Vec<(&str, Vec<&str>)> {
    let mut out: Vec<(&str, Vec<&str>)> = Vec::new();
    for line in dump.lines() {
        if line.starts_with("== ") {
            out.push((line, Vec::new()));
        } else if let Some((_, lines)) = out.last_mut() {
            lines.push(line);
        }
    }
    out
}

/// The width of `{y:>3} |` before a row's cells in a dump.
const ROW_PREFIX: usize = 5;

/// How many differing lines a failure shows per size.
const SHOWN: usize = 6;

/// How many failing scenes are shown in full.
const SHOWN_SCENES: usize = 5;

/// What differs between a scene's golden dump and its dump now, size by
/// size and line by line (`None`: nothing).
fn difference(name: &str, golden: &str, now: &str) -> Option<String> {
    if golden == now {
        return None;
    }
    let mut msg = format!("scene `{name}` differs from src/tui/view/golden/{name}.txt\n");
    let old = sections(golden);
    let new = sections(now);
    let sizes = |s: &[(&str, Vec<&str>)]| s.iter().map(|(h, _)| h.to_string()).collect::<Vec<_>>();
    if sizes(&old) != sizes(&new) {
        msg.push_str(&format!(
            "  sizes: golden {:?}, now {:?}\n",
            sizes(&old),
            sizes(&new)
        ));
    }
    for (head, new_lines) in &new {
        let Some((_, old_lines)) = old.iter().find(|(h, _)| h == head) else {
            continue;
        };
        if old_lines == new_lines {
            continue;
        }
        let size = head.trim_start_matches("== ");
        let n = old_lines.len().max(new_lines.len());
        let differing: Vec<usize> = (0..n)
            .filter(|&i| old_lines.get(i) != new_lines.get(i))
            .collect();
        msg.push_str(&format!(
            "  at {size}: {} line(s) differ{}\n",
            differing.len(),
            if differing.len() > SHOWN {
                format!(", the first {SHOWN}:")
            } else {
                ":".into()
            }
        ));
        for &i in differing.iter().take(SHOWN) {
            let o = old_lines.get(i).copied().unwrap_or("(none)");
            let w = new_lines.get(i).copied().unwrap_or("(none)");
            let at = |mark: &str| new_lines.iter().position(|l| *l == mark);
            let part = match (at("-- styles"), at("-- hidden")) {
                (_, Some(h)) if i > h => "hidden cell of row",
                (Some(s), _) if i > s => "styles of row",
                _ => "row",
            };
            // (a row: the screen column, in cells, where it starts to differ)
            let col = if part == "row" {
                let at = o
                    .chars()
                    .zip(w.chars())
                    .position(|(a, b)| a != b)
                    .unwrap_or(o.chars().count().min(w.chars().count()));
                let before: String = o.chars().take(at).collect();
                format!(
                    ", from column {}",
                    width(&before).saturating_sub(ROW_PREFIX)
                )
            } else if part == "styles of row" {
                // the first run that differs, by the cell it starts at
                let runs = |l: &str| -> Vec<String> {
                    l.trim_start()
                        .split_once(' ')
                        .map_or("", |(_, r)| r)
                        .split("  ")
                        .map(str::to_string)
                        .collect()
                };
                let (a, b) = (runs(o), runs(w));
                let start = |r: Option<&String>| {
                    r.and_then(|r| r.split([' ', '-']).next()?.parse::<u16>().ok())
                };
                let i = (0..a.len().max(b.len()))
                    .find(|&i| a.get(i) != b.get(i))
                    .unwrap_or(0);
                match (start(a.get(i)), start(b.get(i))) {
                    (Some(x), Some(y)) => format!(", from cell {}", x.min(y)),
                    (Some(x), None) | (None, Some(x)) => format!(", from cell {x}"),
                    (None, None) => String::new(),
                }
            } else {
                String::new()
            };
            msg.push_str(&format!(
                "    {part} {}{col}:\n      golden: {o}\n      now:    {w}\n",
                o.split_whitespace().next().unwrap_or("?")
            ));
        }
    }
    Some(msg)
}

fn golden_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/tui/view/golden")
}

#[test]
fn every_scene_draws_as_its_golden_file() {
    let update = std::env::var_os(UPDATE_VAR).is_some_and(|v| v == "1");
    let dir = golden_dir();
    let mut failures = Vec::new();
    let mut known = Vec::new();
    let mut compared = 0;
    for &(name, build, sizes) in SCENES {
        let now = scene_dump(name, build, sizes);
        let path = dir.join(format!("{name}.txt"));
        if update {
            std::fs::create_dir_all(&dir).unwrap();
            if std::fs::read_to_string(&path).ok().as_deref() != Some(now.as_str()) {
                std::fs::write(&path, &now).unwrap();
            }
            continue;
        }
        let Ok(golden) = std::fs::read_to_string(&path) else {
            failures.push(format!(
                "scene `{name}` has no golden file {}: write it with {UPDATE_VAR}=1",
                path.display()
            ));
            continue;
        };
        compared += sizes.len();
        let diff = difference(name, &golden, &now);
        match (diff, KNOWN_DIFFERENCES.iter().find(|(n, _)| *n == name)) {
            (None, None) => {}
            (Some(d), None) => failures.push(d),
            (Some(d), Some((_, why))) => known.push(format!("{d}  (known: {why})")),
            (None, Some(_)) => failures.push(format!(
                "scene `{name}` matches its golden file again: remove it from KNOWN_DIFFERENCES"
            )),
        }
    }
    // a file without a scene is a scene removed or renamed
    let names: Vec<String> = SCENES.iter().map(|(n, _, _)| format!("{n}.txt")).collect();
    let files = std::fs::read_dir(&dir).into_iter().flatten().flatten();
    for file in files.map(|e| e.file_name().to_string_lossy().into_owned()) {
        if !names.contains(&file) {
            if update {
                std::fs::remove_file(dir.join(&file)).unwrap();
            } else {
                failures.push(format!("golden file {file} belongs to no scene"));
            }
        }
    }
    for k in &known {
        eprintln!("known difference: {k}");
    }
    // in full for the first few; a change everywhere names the rest
    let mut shown = failures
        .iter()
        .take(SHOWN_SCENES)
        .cloned()
        .collect::<Vec<_>>();
    if failures.len() > SHOWN_SCENES {
        let rest: Vec<&str> = failures[SHOWN_SCENES..]
            .iter()
            .map(|f| f.lines().next().unwrap_or(""))
            .collect();
        shown.push(format!(
            "and {} more:\n  {}\n",
            rest.len(),
            rest.join("\n  ")
        ));
    }
    assert!(
        failures.is_empty(),
        "{compared} screens compared; {} failure(s):\n\n{}\n\
         (an intended change: rewrite the files with {UPDATE_VAR}=1 and review their diff)",
        failures.len(),
        shown.join("\n")
    );
}

#[test]
fn scene_names_are_unique_file_names() {
    let mut seen = std::collections::HashSet::new();
    for (name, _, sizes) in SCENES {
        assert!(seen.insert(*name), "{name} twice");
        assert!(!sizes.is_empty(), "{name}: no size");
        assert!(
            name.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
            "{name}"
        );
    }
    for (name, _) in KNOWN_DIFFERENCES {
        assert!(seen.contains(name), "{name} is no scene");
    }
}

/// Drawing a scene twice gives the same dump (nothing depends on the time
/// or on the order of a hash map).
#[test]
fn every_scene_dumps_the_same_twice() {
    for &(name, build, sizes) in SCENES {
        for &size in sizes {
            assert_eq!(draw_scene(build, size), draw_scene(build, size), "{name}");
        }
    }
}

// ----- the dump itself --------------------------------------------------------------

fn buffer(w: u16, h: u16) -> Buffer {
    Buffer::empty(Rect::new(0, 0, w, h))
}

#[test]
fn an_empty_buffer_dumps_its_size_only() {
    assert_eq!(dump(&buffer(0, 0)), "== 0x0\n-- styles\n");
    assert_eq!(dump(&buffer(3, 0)), "== 3x0\n-- styles\n");
    assert_eq!(
        dump(&buffer(0, 2)),
        "== 0x2\n  0 ||\n  1 ||\n-- styles\n  0 -\n  1 -\n"
    );
}

#[test]
fn the_dump_shows_every_symbol_and_style_run() {
    let mut b = buffer(8, 2);
    b.set_string(
        0,
        0,
        "ab",
        Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD),
    );
    b.set_string(2, 0, "日", Style::new().bg("#0102ff".parse().unwrap()));
    b.set_string(
        7,
        1,
        "z",
        Style::new()
            .fg("208".parse().unwrap())
            .add_modifier(Modifier::REVERSED),
    );
    b[(5, 1)].set_symbol("");
    b[(6, 1)].set_diff_option(CellDiffOption::Skip);
    assert_eq!(
        dump(&b),
        "== 8x2\n\
         \x20 0 |ab日    |\n\
         \x20 1 |      z|\n\
         -- styles\n\
         \x20 0 0-1 Cyan/-+BOLD  2 -/Rgb(1,2,255)\n\
         \x20 1 7 Indexed(208)/-+REVERSED\n\
         -- hidden\n\
         \x20 1   5 empty\n\
         \x20 1   6 Skip\n"
    );
    // a symbol left under a wide character is shown
    let mut b = buffer(3, 1);
    b.set_string(0, 0, "日", Style::new());
    b[(1, 0)].set_symbol("x");
    assert!(dump(&b).contains("  0   1 \"x\" under a wide character"));
}

#[test]
fn the_version_is_masked_to_its_width() {
    let mut b = buffer(20, 1);
    b.set_string(1, 0, VERSION, Style::new());
    let d = dump(&b);
    assert!(!d.contains(VERSION), "{d}");
    let row = d.lines().nth(1).unwrap();
    assert_eq!(width(row), 4 + 1 + 20 + 1, "{d}");
    assert!(row.contains(" v#"), "{d}");
    // bare, as another machine's version
    let mut b = buffer(20, 1);
    b.set_string(1, 0, &VERSION[1..], Style::new());
    let d = dump(&b);
    assert!(!d.contains(&VERSION[1..]), "{d}");
    assert_eq!(width(d.lines().nth(1).unwrap()), 4 + 1 + 20 + 1, "{d}");
}

#[test]
fn a_difference_names_the_scene_size_and_rows() {
    let golden = "# scene s\n== 4x1\n  0 |abcd|\n-- styles\n  0 -\n";
    assert_eq!(difference("s", golden, golden), None);
    let now = "# scene s\n== 4x1\n  0 |abXd|\n-- styles\n  0 2 Red/-\n";
    let d = difference("s", golden, now).unwrap();
    assert!(d.contains("scene `s` differs"), "{d}");
    assert!(d.contains("at 4x1: 2 line(s) differ:"), "{d}");
    assert!(d.contains("row 0, from column 2:"), "{d}");
    assert!(d.contains("golden:   0 |abcd|"), "{d}");
    assert!(d.contains("now:      0 |abXd|"), "{d}");
    assert!(d.contains("styles of row 0, from cell 2:"), "{d}");
    // a style: the cell its first differing run starts at
    let d = difference(
        "s",
        "== 9x1\n  0 |abcdefghi|\n-- styles\n  0 0-1 Red/-  5-8 -/-+DIM\n",
        "== 9x1\n  0 |abcdefghi|\n-- styles\n  0 0-1 Red/-  5-6 -/-+DIM\n",
    )
    .unwrap();
    assert!(d.contains("styles of row 0, from cell 5:"), "{d}");
    // columns are cells: a wide character counts two
    let d = difference("s", "== 3x1\n  0 |日a|\n", "== 3x1\n  0 |日b|\n").unwrap();
    assert!(d.contains("row 0, from column 2:"), "{d}");
    // a size gone or added is said
    let other = "# scene s\n== 5x1\n  0 |abcde|\n-- styles\n  0 -\n";
    let d = difference("s", golden, other).unwrap();
    assert!(
        d.contains("sizes: golden [\"== 4x1\"], now [\"== 5x1\"]"),
        "{d}"
    );
    // many differing rows: only the first few
    let many = |c: char| {
        let mut s = String::from("== 1x9\n");
        for y in 0..9 {
            s.push_str(&format!("{y:>3} |{c}|\n"));
        }
        s
    };
    let d = difference("s", &many('a'), &many('b')).unwrap();
    assert!(d.contains("9 line(s) differ, the first 6:"), "{d}");
    assert_eq!(d.matches("golden:").count(), SHOWN, "{d}");
}
