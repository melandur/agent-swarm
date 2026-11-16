//! Render tests: draw into ratatui's `TestBackend` and inspect the buffer.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;

use super::*;
use crate::core::model::Group;
use crate::core::tmux::{PaneInfo, TmuxSnapshot};
use crate::tui::app::{Msg, Now, PreviewUpdate, Settings, StatusUpdate};
use crate::tui::rows::tests::{group, sess};

const WALL0: i64 = 1_800_000_000_000;

fn now() -> Now {
    Now {
        mono: Instant::now(),
        wall_ms: WALL0,
    }
}

fn settings() -> Settings {
    Settings {
        tools: vec!["claude".into(), "shell".into()],
        default_tool: "claude".into(),
        accounts: vec![],
        default_account: None,
        home: Some(PathBuf::from("/home/u")),
        cwd: Some("/home/u".into()),
        detach_key: "C-q".into(),
        scope_group: None,
        no_color: false,
    }
}

fn pane(name: &str) -> PaneInfo {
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
        current_command: "claude".into(),
        current_path: "/".into(),
        activity: (WALL0 - 5_000) / 1000,
        attached: 0,
        width: 200,
        height: 50,
        pane_count: 1,
    }
}

fn sample_sessions() -> (Vec<Session>, Vec<Group>) {
    let mut s = vec![
        sess("a1", "api", Some("work"), Status::Running),
        sess("a2", "api-tests", Some("work"), Status::Waiting),
        sess(
            "a3",
            "a really long session title that cannot possibly fit in the list pane",
            Some("work"),
            Status::Idle,
        ),
        sess(
            "a4",
            "日本語のタイトルはとても長いです本当に長い",
            None,
            Status::Error,
        ),
        sess("a5", "docs", Some("personal"), Status::Stopped),
    ];
    s[1].parent_id = Some("a1".into());
    s[1].status_detail = Some("turn-complete".into());
    s[0].path = "/home/u/code/api".into();
    s[0].account = Some("work".into());
    for x in &mut s {
        x.status_updated_at = WALL0 - 90_000;
    }
    (s, vec![group("work"), group("personal")])
}

fn app_with(sessions: Vec<Session>, groups: Vec<Group>, size: (u16, u16)) -> App {
    let n = now();
    let mut app = App::new(settings(), size, n);
    let snap = TmuxSnapshot {
        server_running: true,
        taken_at_ms: WALL0,
        sessions: sessions
            .iter()
            .filter(|s| s.status.is_live())
            .map(|s| (s.tmux_session.clone(), pane(&s.tmux_session)))
            .collect::<HashMap<_, _>>(),
        server_start: None,
        server_pid: None,
    };
    app.update(
        Msg::Status(Box::new(StatusUpdate {
            sessions: Some(sessions),
            groups: Some(groups),
            snapshot: Some(snap),
            tmux_error: None,
            error: None,
            elapsed: Duration::from_micros(2_345),
            deaths: None,
            recover: None,
        })),
        n,
    );
    app
}

fn sample_app(size: (u16, u16)) -> App {
    let (s, g) = sample_sessions();
    app_with(s, g, size)
}

fn draw(app: &App, w: u16, h: u16) -> Buffer {
    let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
    t.draw(|f| render(app, f)).unwrap();
    t.backend().buffer().clone()
}

/// Buffer rows as strings (wide characters are followed by their padding
/// cell, which is skipped).
fn text(buf: &Buffer) -> Vec<String> {
    let area = buf.area;
    (0..area.height)
        .map(|y| {
            let mut line = String::new();
            let mut skip = 0;
            for x in 0..area.width {
                if skip > 0 {
                    skip -= 1;
                    continue;
                }
                let sym = buf[(x, y)].symbol();
                skip = width(sym).saturating_sub(1);
                line.push_str(sym);
            }
            line
        })
        .collect()
}

fn screen(buf: &Buffer) -> String {
    text(buf).join("\n")
}

fn key(app: &mut App, code: KeyCode) {
    app.update(Msg::Key(KeyEvent::new(code, KeyModifiers::NONE)), now());
}

#[test]
fn main_screen_shows_groups_sessions_preview_and_summary() {
    let mut app = sample_app((120, 30));
    app.update(
        Msg::Preview(Box::new(PreviewUpdate {
            id: "a1".into(),
            result: Ok(crate::tui::ansi::parse(
                "\u{1b}[32m> working on it\u{1b}[0m\nline two",
            )),
            activity: 0,
            captured_at_ms: WALL0,
            lines: 20,
            recorded: false,
        })),
        now(),
    );
    let buf = draw(&app, 120, 30);
    let s = screen(&buf);
    let lines = text(&buf);
    // list: ungrouped first with a header (groups exist), then groups
    assert!(s.contains("(ungrouped)"), "{s}");
    assert!(s.contains("▾ work (3)"), "{s}");
    assert!(s.contains("▾ personal (1)"), "{s}");
    // the first session is selected and marked
    let sel = lines.iter().find(|l| l.contains('›')).unwrap();
    assert!(sel.contains("日本語"), "{sel}");
    // child nested under its parent
    let api = lines.iter().position(|l| l.contains("● api ")).unwrap();
    assert!(
        lines[api + 1].contains("└ ◉ api-tests"),
        "{}",
        lines[api + 1]
    );
    // long title truncated with an ellipsis, border intact on every row
    assert!(s.contains("a really long session title"));
    assert!(s.contains('…'));
    let list_right = app.areas().list.width - 1;
    for y in 1..app.areas().list.height - 1 {
        assert_eq!(buf[(list_right, y)].symbol(), "│", "row {y}:\n{s}");
    }
    // summary with counts, pass time and tmux state
    let last = lines.last().unwrap();
    assert!(last.contains("◉ 1 waiting"), "{last}");
    assert!(last.contains("✗ 1 error"), "{last}");
    assert!(last.contains("pass 2.3ms"), "{last}");
    assert!(last.contains("tmux ✓"), "{last}");
    // hints line
    assert!(lines[lines.len() - 2].contains("attach"));

    // select "api" and check its preview header and body
    key(&mut app, KeyCode::Down); // work header
    key(&mut app, KeyCode::Down); // api
    let buf = draw(&app, 120, 30);
    let s = screen(&buf);
    assert!(s.contains("● running"), "{s}");
    assert!(s.contains("~/code/api"), "{s}");
    assert!(s.contains("account work"), "{s}");
    assert!(s.contains("> working on it"), "{s}");
    assert!(s.contains("line two"), "{s}");
    // the captured colour survives
    let (x, y) = find(&buf, ">").unwrap();
    assert_eq!(buf[(x, y)].fg, Color::Green);
}

fn find(buf: &Buffer, needle: &str) -> Option<(u16, u16)> {
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            if buf[(x, y)].symbol() == needle {
                return Some((x, y));
            }
        }
    }
    None
}

#[test]
fn wide_titles_never_overflow_the_list() {
    for w in [72u16, 80, 100, 121, 200] {
        let app = sample_app((w, 24));
        let buf = draw(&app, w, 24);
        let right = app.areas().list.width - 1;
        for y in 1..app.areas().list.height - 1 {
            assert_eq!(
                buf[(right, y)].symbol(),
                "│",
                "width {w} row {y}:\n{}",
                screen(&buf)
            );
        }
    }
}

#[test]
fn empty_and_loading_states() {
    let app = App::new(settings(), (100, 20), now());
    let s = screen(&draw(&app, 100, 20));
    assert!(s.contains("loading…"), "{s}");
    let app = app_with(vec![], vec![], (100, 20));
    let s = screen(&draw(&app, 100, 20));
    assert!(s.contains("No sessions yet."), "{s}");
    assert!(s.contains("Press n to create one."), "{s}");
    assert!(s.contains("No session selected."), "{s}");
    assert!(s.contains("no sessions"), "{s}");
}

#[test]
fn tmux_problems_are_indicators_not_error_screens() {
    let (sessions, groups) = sample_sessions();
    let mut app = App::new(settings(), (100, 20), now());
    app.update(
        Msg::Status(Box::new(StatusUpdate {
            sessions: Some(sessions.clone()),
            groups: Some(groups.clone()),
            snapshot: Some(TmuxSnapshot {
                server_running: false,
                ..TmuxSnapshot::default()
            }),
            elapsed: Duration::from_millis(1),
            ..StatusUpdate::default()
        })),
        now(),
    );
    let s = screen(&draw(&app, 100, 20));
    assert!(s.contains("tmux: no server"), "{s}");
    assert!(s.contains("api"), "the list is still shown: {s}");
    app.update(
        Msg::Status(Box::new(StatusUpdate {
            sessions: Some(sessions),
            groups: Some(groups),
            snapshot: None,
            tmux_error: Some("tmux list-panes timed out after 5000 ms (killed)".into()),
            error: None,
            elapsed: Duration::from_millis(5000),
            deaths: None,
            recover: None,
        })),
        now(),
    );
    let s = screen(&draw(&app, 100, 20));
    assert!(s.contains("tmux ✗ tmux list-panes timed out"), "{s}");
    assert!(s.contains("api"), "{s}");
}

#[test]
fn narrow_terminals_drop_the_preview() {
    let app = sample_app((60, 20));
    let buf = draw(&app, 60, 20);
    let s = screen(&buf);
    assert!(app.areas().preview.is_none());
    assert!(s.contains("work"), "{s}");
    assert_eq!(text(&buf)[0].chars().last(), Some('╮'), "{s}");
}

#[test]
fn dialogs_and_overlays_render() {
    let mut app = sample_app((100, 30));
    key(&mut app, KeyCode::Char('?'));
    let s = screen(&draw(&app, 100, 30));
    assert!(s.contains("keys"), "{s}");
    assert!(
        s.contains("attach (offers to start a stopped session)"),
        "{s}"
    );
    key(&mut app, KeyCode::Esc);

    key(&mut app, KeyCode::Char('n'));
    let s = screen(&draw(&app, 100, 30));
    assert!(s.contains("New session"), "{s}");
    assert!(s.contains("Path"), "{s}");
    assert!(s.contains("Enter create"), "{s}");
    key(&mut app, KeyCode::Esc);

    key(&mut app, KeyCode::Char('d'));
    let s = screen(&draw(&app, 100, 30));
    assert!(s.contains("Delete session"), "{s}");
    assert!(s.contains("[N]o"), "{s}");
    key(&mut app, KeyCode::Esc);

    key(&mut app, KeyCode::Char('R'));
    let s = screen(&draw(&app, 100, 30));
    assert!(s.contains("Rename"), "{s}");
    key(&mut app, KeyCode::Esc);

    key(&mut app, KeyCode::Char('m'));
    let s = screen(&draw(&app, 100, 30));
    assert!(s.contains("Move to group"), "{s}");
    key(&mut app, KeyCode::Esc);

    key(&mut app, KeyCode::Char('/'));
    for c in "api".chars() {
        key(&mut app, KeyCode::Char(c));
    }
    let buf = draw(&app, 100, 30);
    let s = screen(&buf);
    assert!(s.contains("/api"), "{s}");
    assert!(!s.contains("docs"), "{s}");
}

/// Every combination of state and size renders without panicking, and
/// tiny sizes still produce some output.
#[test]
fn renders_at_every_size_without_panicking() {
    let mut states: Vec<App> = vec![
        App::new(settings(), (80, 24), now()),
        app_with(vec![], vec![], (80, 24)),
        sample_app((80, 24)),
    ];
    let open = |code: KeyCode| {
        let mut a = sample_app((80, 24));
        key(&mut a, code);
        a
    };
    for code in [
        KeyCode::Char('?'),
        KeyCode::Char('n'),
        KeyCode::Char('d'),
        KeyCode::Char('R'),
        KeyCode::Char('m'),
        KeyCode::Char('/'),
        KeyCode::Char('w'),
        KeyCode::Tab,
    ] {
        states.push(open(code));
    }
    let mut on_group = sample_app((80, 24));
    key(&mut on_group, KeyCode::Down);
    states.push(on_group);
    let sizes: Vec<(u16, u16)> = [0u16, 1, 2, 3, 5, 9, 15, 16, 20, 33, 71, 72, 80, 133, 250]
        .iter()
        .flat_map(|w| [0u16, 1, 2, 3, 4, 5, 7, 8, 10, 24, 61].map(|h| (*w, h)))
        .collect();
    for app in &mut states {
        for &(w, h) in &sizes {
            app.update(Msg::Resize(w, h), now());
            let buf = draw(app, w, h);
            if w >= 3 && h >= 1 {
                assert!(
                    buf.content.iter().any(|c| c.symbol() != " "),
                    "blank screen at {w}x{h}"
                );
            }
        }
    }
}

#[test]
fn tiny_terminal_still_shows_the_selection() {
    let app = sample_app((12, 3));
    let s = screen(&draw(&app, 12, 3));
    assert!(s.contains('›'), "{s}");
}

#[test]
fn recover_banner_death_header_and_recorded_tail() {
    use crate::core::death::{Cause, DeathRecord};
    use crate::core::recover::RecoverSummary;
    let (mut s, g) = sample_sessions();
    s[4].launch_gen = 2;
    s[4].desired_running = true;
    let d = DeathRecord {
        id: 1,
        session_id: s[4].id.clone(),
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
    let mut app = app_with(s.clone(), g.clone(), (120, 30));
    let n = now();
    app.update(
        Msg::Status(Box::new(StatusUpdate {
            sessions: Some(s),
            groups: Some(g),
            snapshot: None,
            tmux_error: None,
            error: None,
            elapsed: Duration::from_millis(1),
            deaths: Some([("a5".to_string(), d)].into_iter().collect()),
            recover: Some(RecoverSummary {
                count: 1,
                after_server_exit: true,
            }),
        })),
        n,
    );
    let buf = draw(&app, 120, 30);
    let lines = text(&buf);
    let hints = &lines[lines.len() - 2];
    assert!(
        hints.contains("1 session was running before the last server exit — press v to recover"),
        "{hints}"
    );
    // select "docs" (stopped): the header explains how it ended
    while app.selected_session().is_none_or(|x| x.title != "docs") {
        key(&mut app, KeyCode::Down);
    }
    app.update(
        Msg::Preview(Box::new(PreviewUpdate {
            id: "a5".into(),
            result: Ok(crate::tui::ansi::parse("final words\nbye")),
            activity: 0,
            captured_at_ms: WALL0,
            lines: 20,
            recorded: true,
        })),
        now(),
    );
    let s = screen(&draw(&app, 120, 30));
    assert!(s.contains("stopped: tmux server exited"), "{s}");
    assert!(s.contains("was running (v recovers)"), "{s}");
    assert!(s.contains("last output before it ended"), "{s}");
    assert!(s.contains("final words"), "{s}");
}

#[test]
fn no_color_draws_without_colours() {
    let mut app = sample_app((120, 30));
    app.update(
        Msg::Preview(Box::new(PreviewUpdate {
            id: "a1".into(),
            result: Ok(crate::tui::ansi::parse("\u{1b}[31mred\u{1b}[0m")),
            activity: 0,
            captured_at_ms: WALL0,
            lines: 20,
            recorded: false,
        })),
        now(),
    );
    let coloured = draw(&app, 120, 30);
    assert!(
        coloured.content.iter().any(|c| c.fg != Color::Reset),
        "colours are used by default"
    );
    app.settings.no_color = true;
    let plain = draw(&app, 120, 30);
    assert!(
        plain
            .content
            .iter()
            .all(|c| c.fg == Color::Reset && c.bg == Color::Reset),
        "NO_COLOR leaves no colour"
    );
    // the selection is still visible (reverse video)
    assert!(
        plain
            .content
            .iter()
            .any(|c| c.modifier.contains(Modifier::REVERSED))
    );
    assert_eq!(screen(&plain), screen(&coloured));
}

#[test]
fn child_dialog_names_the_parent() {
    let mut app = sample_app((120, 30));
    key(&mut app, KeyCode::Char('c'));
    let s = screen(&draw(&app, 120, 30));
    assert!(s.contains("New child of '日本語"), "{s}");
}
