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
use crate::core::model::{Group, Session};
use crate::core::tmux::{PaneInfo, TmuxSnapshot};
use crate::tui::app::{Msg, Now, PreviewUpdate, Settings, StatusUpdate};
use crate::tui::rows::tests::{group, sess};
use crate::tui::theme::Theme;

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
        machine_name: "local".into(),
        no_color: false,
        // the tests below assume the terminal theme; the agent-deck one
        // has its own tests
        theme: Theme::Terminal,
        notify: Default::default(),
        sounds: vec!["bell".into(), "complete".into(), "message".into()],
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
    // the first session is selected
    let sel = &lines[usize::from(selected_y(&app))];
    assert!(sel.contains("日本語"), "{sel}");
    // sessions hang off their group as a tree, the child one level deeper
    let api = lines.iter().position(|l| l.contains("├─ ● api ")).unwrap();
    assert!(
        lines[api + 1].contains("│  └─ ◉ api-tests"),
        "{}",
        lines[api + 1]
    );
    assert!(lines[api + 2].contains("└─ ○ a really long"), "{s}");
    // long title truncated with an ellipsis, divider intact on every row
    assert!(s.contains("a really long session title"));
    assert!(s.contains('…'));
    let a = app.areas();
    let d = a.divider.unwrap();
    assert_eq!(buf[(d.x, a.titles.unwrap().y)].symbol(), "┬", "{s}");
    for y in a.list_inner.y..a.list_inner.y + a.list_inner.height {
        assert_eq!(buf[(d.x, y)].symbol(), "│", "row {y}:\n{s}");
    }
    // header: name, counts, pass time, tmux state, version
    let top = &lines[0];
    assert!(top.contains("agent-swarm"), "{top}");
    assert!(top.contains("◉ 1 waiting"), "{top}");
    assert!(top.contains("✕ 1 error"), "{top}");
    assert!(top.contains("pass 2.3ms"), "{top}");
    assert!(top.contains("tmux ✓"), "{top}");
    assert!(
        top.contains(concat!("v", env!("CARGO_PKG_VERSION"))),
        "{top}"
    );
    // section titles, key hints in the footer
    assert!(lines[2].contains("SESSIONS 5") && lines[2].contains("PREVIEW"));
    let footer = lines.last().unwrap();
    assert!(
        footer.contains("attach") && footer.contains(" ?  keys"),
        "{footer}"
    );

    // select "api" and check its preview header and body
    key(&mut app, KeyCode::Down); // work header
    key(&mut app, KeyCode::Down); // api
    let buf = draw(&app, 120, 30);
    let s = screen(&buf);
    let lines = text(&buf);
    assert!(s.contains("● running"), "{s}");
    assert!(s.contains("~/code/api"), "{s}");
    let field = |label: &str| {
        lines
            .iter()
            .find(|l| l.contains(&format!("│ {label} ")))
            .unwrap_or_else(|| panic!("no {label} field:\n{s}"))
            .clone()
    };
    assert!(field("Status").contains("● running · 1m ago"), "{s}");
    assert!(field("Path").contains("~/code/api"), "{s}");
    assert!(field("Account").contains("work"), "{s}");
    assert!(field("Tool").contains("claude · claude 200×50"), "{s}");
    assert!(s.contains("Output ─"), "{s}");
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
        let a = app.areas();
        let d = a.divider.unwrap();
        for y in a.list_inner.y..a.list_inner.y + a.list_inner.height {
            assert_eq!(
                buf[(d.x, y)].symbol(),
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
    let titles = &text(&buf)[2];
    assert!(titles.contains("SESSIONS"), "{s}");
    assert!(!s.contains("PREVIEW") && !s.contains('┬'), "{s}");
}

/// A long error (a title clash in a group) wraps inside the move, rename
/// and new-session dialogs instead of being cut at the dialog's edge.
#[test]
fn dialog_errors_wrap_and_are_shown_in_full() {
    use crate::tui::app::{ActionOutcome, Effect};
    let clash = "cannot move 'shell': a session titled 'shell' already exists in group \
                 'a-rather-long-group-name'; rename one of them first";
    for (open, w) in [('m', 66u16), ('R', 66), ('n', 78)] {
        let mut app = sample_app((100, 30));
        key(&mut app, KeyCode::Char(open));
        // (the new-session dialog needs a path, which it has from the cwd)
        let fx = app.update(
            Msg::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE)),
            now(),
        );
        assert!(fx.is_empty());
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
            .unwrap_or_else(|| panic!("{open}: no action ran"));
        app.update(
            Msg::ActionDone(ActionOutcome {
                req,
                result: Err(clash.into()),
            }),
            now(),
        );
        let s = screen(&draw(&app, 100, 30));
        let lines = error_lines(Some(&clash.to_string()), popup_inner_width(w));
        assert!(lines.len() > 1, "{open}: the message should need wrapping");
        for l in &lines {
            let text: String = l.spans.iter().map(|s| s.content.as_ref()).collect();
            assert!(s.contains(text.trim()), "{open}: {text:?} missing:\n{s}");
        }
        // the hint line below the error is still there
        assert!(s.contains("Esc cancel"), "{open}:\n{s}");
    }
}

#[test]
fn dialogs_and_overlays_render() {
    let mut app = sample_app((100, 30));
    key(&mut app, KeyCode::Char('?'));
    let s = screen(&draw(&app, 100, 30));
    assert!(s.contains("Key bindings"), "{s}");
    assert!(s.contains("NAVIGATION"), "{s}");
    assert!(s.contains("Attach (fold a group)"), "{s}");
    assert!(s.contains("Esc/?  close"), "{s}");
    assert!(s.contains("Press a key to bind it to 'Move down'."), "{s}");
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
    assert!(s.contains("[Y]es   [n]o"), "{s}");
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
    let buf = draw(&app, 12, 3);
    let a = app.areas();
    // the bar reaches the list's right edge
    let edge = &buf[(a.list.x + a.list.width - 1, selected_y(&app))];
    assert!(
        edge.modifier.contains(Modifier::REVERSED),
        "{}",
        screen(&buf)
    );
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
    // the banner sits in the header's chips line; the footer keeps the hints
    let banner = "1 session was running before the last server exit — press v to recover";
    assert!(lines[1].contains(banner), "{}", lines[1]);
    assert!(lines.last().unwrap().contains("attach"));
    // without a chips line (short terminal) the footer carries it
    app.update(Msg::Resize(120, 12), now());
    let lines = text(&draw(&app, 120, 12));
    assert!(lines.last().unwrap().contains(banner), "{lines:?}");
    // narrow: a short form
    app.update(Msg::Resize(60, 20), now());
    let lines = text(&draw(&app, 60, 20));
    assert!(lines[1].contains("⚠ 1 to recover (v)"), "{}", lines[1]);
    app.update(Msg::Resize(120, 30), now());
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
    assert!(
        s.contains("Last exit     tmux server exited · 1m ago"),
        "{s}"
    );
    assert!(s.contains("■ stopped"), "{s}");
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

/// The sample sessions with `api` given a conversation it can be forked
/// from.
fn sample_with_conversation() -> (Vec<Session>, Vec<Group>) {
    let (mut s, g) = sample_sessions();
    s[0].tool_session_id = Some("0a1b2c3d-1111-4222-8333-444455556666".into());
    s[0].tool_resumable = true;
    (s, g)
}

fn select_title(mut app: App, title: &str) -> App {
    while app.selected_session().is_none_or(|x| x.title != title) {
        key(&mut app, KeyCode::Down);
    }
    app
}

#[test]
fn fork_dialog_shows_the_prefilled_name_group_and_start() {
    let (s, g) = sample_with_conversation();
    let mut app = select_title(app_with(s, g, (120, 30)), "api");
    key(&mut app, KeyCode::Char('F'));
    let rows = popup_rows(&draw(&app, 120, 30));
    let all = rows.join("\n");
    let row = |label: &str| {
        rows.iter()
            .find(|r| r.contains(label))
            .unwrap_or_else(|| panic!("no {label}:\n{all}"))
            .split_whitespace()
            .collect::<Vec<_>>()
    };
    assert_eq!(row("Name"), ["▌", "Name", "api-fork"]);
    assert_eq!(row("Group"), ["Group", "work"]);
    assert_eq!(row("Start"), ["Start", "yes"]);
    assert!(all.contains("Enter fork · Esc cancel"), "{all}");
    let s = screen(&draw(&app, 120, 30));
    assert!(s.contains("Fork 'api'"), "{s}");
    // an emptied name shows what it defaults to
    app.update(
        Msg::Key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL)),
        now(),
    );
    let all = popup_rows(&draw(&app, 120, 30)).join("\n");
    assert!(all.contains("default: <title>-fork"), "{all}");
}

/// The fork chips are offered after `child` for a session that can be
/// forked (Claude, with a conversation), never for one that cannot; they
/// follow `[keys]` like every chip.
#[test]
fn fork_chips_only_for_sessions_that_can_be_forked() {
    let (s, g) = sample_with_conversation();
    let app = select_title(app_with(s.clone(), g.clone(), (220, 30)), "api");
    assert_eq!(
        footer_chips(&app, 220, 30)[0],
        [
            "⏎ attach",
            "x stop",
            "r restart",
            "n new",
            "c child",
            "f fork",
            "F fork…",
            "R rename",
            "m move",
            "y copy name",
            "d delete"
        ]
    );
    // a stopped one too (forking does not need it running)
    let mut stopped = s.clone();
    stopped[0].status = Status::Stopped;
    let app = select_title(app_with(stopped, g.clone(), (220, 30)), "api");
    assert!(footer_chips(&app, 220, 30)[0].contains(&"f fork".to_string()));
    // api-tests has no conversation: no fork chips
    let app = select_title(app_with(s.clone(), g.clone(), (220, 30)), "api-tests");
    let chips = footer_chips(&app, 220, 30);
    assert!(!chips[0].iter().any(|c| c.contains("fork")), "{chips:?}");
    // rebound and unbound
    let app = select_title(
        with_keys(
            app_with(s.clone(), g.clone(), (220, 30)),
            "fork = \"ctrl+f\"\nfork_options = \"\"",
        ),
        "api",
    );
    let chips = footer_chips(&app, 220, 30);
    assert!(chips[0].contains(&"^f fork".to_string()), "{chips:?}");
    assert!(!chips[0].iter().any(|c| c.contains("fork…")), "{chips:?}");
    // on a narrow footer the fork chips go before `child`
    let app = select_title(app_with(s, g, (100, 30)), "api");
    let hints = bars::footer_hints(&app);
    let prio = |label: &str| hints.iter().find(|h| h.label == label).unwrap().prio;
    assert!(prio("fork") > prio("child") && prio("fork…") > prio("fork"));
    assert!(prio("archived") > prio("fork…"));
}

#[test]
fn the_keys_screen_lists_both_fork_actions() {
    let mut app = sample_app((120, 70));
    key(&mut app, KeyCode::Char('?'));
    let rows = popup_rows(&draw(&app, 120, 70));
    let fork = keys_row(&rows, "fork");
    assert!(
        fork.contains("Fork session") && fork.contains(" f "),
        "{fork}"
    );
    let options = keys_row(&rows, "fork_options");
    assert!(
        options.contains("Fork with options") && options.contains(" F "),
        "{options}"
    );
    // listed right after the new child
    let at = |id: &str| rows.iter().position(|r| r == keys_row(&rows, id)).unwrap();
    assert_eq!(at("fork"), at("new_child") + 1);
    assert_eq!(at("fork_options"), at("fork") + 1);
}

/// Cells of row `y` whose symbol is in `needle`'s text, as (x, cell).
fn cells_of<'b>(buf: &'b Buffer, y: u16, needle: &str) -> Vec<&'b ratatui::buffer::Cell> {
    let line = &text(buf)[usize::from(y)];
    let start = line
        .find(needle)
        .unwrap_or_else(|| panic!("{needle:?} not in {line:?}"));
    let x0 = width(&line[..start]);
    (0..width(needle))
        .map(|i| &buf[(u16::try_from(x0 + i).unwrap(), y)])
        .collect()
}

/// The screen row of the selected list row.
fn selected_y(app: &App) -> u16 {
    let inner = app.areas().list_inner;
    let scroll = list_scroll(app, usize::from(inner.height));
    // (counting the blank lines between machines)
    let gaps = (scroll + 1..=app.selected)
        .filter(|&i| crate::tui::rows::gap_above(&app.rows, i))
        .count();
    inner.y + u16::try_from(app.selected - scroll + gaps).unwrap()
}

fn row_of(buf: &Buffer, needle: &str) -> u16 {
    let y = text(buf)
        .iter()
        .position(|l| l.contains(needle))
        .unwrap_or_else(|| panic!("{needle:?} not on screen:\n{}", screen(buf)));
    u16::try_from(y).unwrap()
}

#[test]
fn header_counts_and_status_filter_chips() {
    let mut app = sample_app((120, 30));
    let buf = draw(&app, 120, 30);
    let lines = text(&buf);
    let top = &lines[0];
    // every status with its glyph, count and name, in the Tab order
    for want in [
        "◉ 1 waiting",
        "● 1 running",
        "○ 1 idle",
        "✕ 1 error",
        "■ 1 stopped",
    ] {
        assert!(top.contains(want), "{want}: {top}");
    }
    assert!(top.find("waiting") < top.find("running"), "{top}");
    // glyph and count carry the status colour (as agent-deck's), the words
    // the default one; nothing bold (changed deliberately: the glyphs of
    // waiting and error were bold, the counts in the default colour)
    for (count, c) in [
        ("◉ 1", Color::Yellow),
        ("✕ 1", Color::Red),
        ("● 1", Color::Green),
        ("○ 1", Color::Reset),
        ("■ 1", Color::DarkGray),
    ] {
        for row in [0, 1] {
            let cells = cells_of(&buf, row, count);
            assert!(
                cells
                    .iter()
                    .all(|x| x.fg == c && !x.modifier.contains(Modifier::BOLD)),
                "{count} on row {row}: {cells:?}"
            );
        }
    }
    for word in [" waiting", " error", " running", " idle", " stopped"] {
        assert!(
            cells_of(&buf, 0, word)
                .iter()
                .all(|c| c.fg == Color::Reset && c.modifier.is_empty()),
            "{word}"
        );
    }
    // chips: "All" is active (reverse video), the others are not
    let chips = &lines[1];
    assert!(chips.contains(" All 5 "), "{chips}");
    assert!(
        cells_of(&buf, 1, " All 5 ")
            .iter()
            .all(|c| c.modifier.contains(Modifier::REVERSED))
    );
    for chip in ["◉ 1", "● 1", "○ 1", "✕ 1", "■ 1"] {
        assert!(
            cells_of(&buf, 1, chip)
                .iter()
                .all(|c| !c.modifier.contains(Modifier::REVERSED)),
            "{chip}"
        );
    }
    // Tab: the waiting chip becomes active and names its status
    key(&mut app, KeyCode::Tab);
    let buf = draw(&app, 120, 30);
    let chips = &text(&buf)[1];
    assert!(chips.contains(" ◉ waiting 1 "), "{chips}");
    assert!(chips.contains("Esc clears"), "{chips}");
    // reverse video in the default colours: the strongest contrast in any
    // theme (a yellow chip would be faint on a light one)
    let active = cells_of(&buf, 1, " ◉ waiting 1 ");
    assert!(
        active
            .iter()
            .all(|c| c.modifier.contains(Modifier::REVERSED | Modifier::BOLD))
    );
    assert!(active.iter().all(|c| c.fg == Color::Reset));
    assert!(
        cells_of(&buf, 1, " All 5 ")
            .iter()
            .all(|c| !c.modifier.contains(Modifier::REVERSED))
    );
    assert!(text(&buf)[2].contains("SESSIONS 1/5"), "{}", text(&buf)[2]);
    // a short terminal has no chips line: the header shows the filter
    app.update(Msg::Resize(120, 12), now());
    let lines = text(&draw(&app, 120, 12));
    assert!(lines[0].contains(" ◉ waiting "), "{}", lines[0]);
    // a text filter shows next to the chips
    key(&mut app, KeyCode::Esc);
    app.update(Msg::Resize(120, 30), now());
    key(&mut app, KeyCode::Char('/'));
    for c in "api".chars() {
        key(&mut app, KeyCode::Char(c));
    }
    key(&mut app, KeyCode::Enter);
    let lines = text(&draw(&app, 120, 30));
    assert!(lines[1].contains("/api"), "{}", lines[1]);
    // narrow: compact counts, the health indicator stays
    let app = sample_app((60, 20));
    let top = &text(&draw(&app, 60, 20))[0];
    assert!(top.contains("◉ 1 ● 1 ○ 1 ✕ 1 ■ 1"), "{top}");
    assert!(top.contains("tmux ✓"), "{top}");
}

#[test]
fn tree_guides_follow_siblings_and_last_children() {
    let mut s = vec![
        sess("p", "parent", Some("g"), Status::Running),
        sess("c1", "kid-one", Some("g"), Status::Idle),
        sess("c2", "kid-two", Some("g"), Status::Waiting),
        sess("gk", "grandkid", Some("g"), Status::Idle),
        sess("o", "other-root", Some("g"), Status::Stopped),
    ];
    s[1].parent_id = Some("p".into());
    s[2].parent_id = Some("p".into());
    s[3].parent_id = Some("c2".into());
    let app = app_with(s.clone(), vec![group("g")], (100, 30));
    let list_w = usize::from(app.areas().list.width);
    // the list column, without its selection gutter
    let lines: Vec<String> = text(&draw(&app, 100, 30))
        .iter()
        .map(|l| l.chars().skip(1).take(list_w - 1).collect())
        .collect();
    let row = |t: &str| -> String {
        lines
            .iter()
            .find(|l| l.contains(t))
            .unwrap_or_else(|| panic!("{t}: {lines:?}"))
            .clone()
    };
    assert!(row("▾ g (5)").starts_with("▾ g (5)"), "{lines:?}");
    assert!(row("parent").starts_with("├─ ● parent"), "{lines:?}");
    assert!(row("kid-one").starts_with("│  ├─ ○ kid-one"), "{lines:?}");
    assert!(row("kid-two").starts_with("│  └─ ◉ kid-two"), "{lines:?}");
    // under a last child, the parent's rail stays but its own is blank
    assert!(
        row("grandkid").starts_with("│     └─ ○ grandkid"),
        "{lines:?}"
    );
    assert!(
        row("other-root").starts_with("└─ ■ other-root"),
        "{lines:?}"
    );
    // the guides are decoration: DarkGray, never the glyph's colour
    let buf = draw(&app, 100, 30);
    let y = row_of(&buf, "kid-one");
    assert_eq!(buf[(1, y)].fg, Color::DarkGray);
    assert_eq!(buf[(4, y)].fg, Color::DarkGray);
    // without groups the roots sit flush left and children hang off them
    for x in &mut s {
        x.group = None;
    }
    let app = app_with(s, vec![], (100, 30));
    let lines: Vec<String> = text(&draw(&app, 100, 30))
        .iter()
        .map(|l| l.chars().skip(1).collect())
        .collect();
    let has = |p: &str| lines.iter().any(|l| l.starts_with(p));
    assert!(has("● parent"), "{lines:?}");
    assert!(has("├─ ○ kid-one"), "{lines:?}");
    assert!(has("└─ ◉ kid-two"), "{lines:?}");
    assert!(has("   └─ ○ grandkid"), "{lines:?}");
}

/// A running session whose turn ended with background work in flight says
/// so after its title and in the preview; other running sessions show no
/// detail in the list. Narrow rows shorten or drop the words, never the
/// tool.
#[test]
fn a_running_row_names_its_background_work() {
    let (mut s, g) = sample_sessions();
    s[0].status_detail = Some("background: 2 agents, 1 shell".into());
    let mut app = app_with(s.clone(), g.clone(), (200, 30));
    app.selected = app
        .rows
        .iter()
        .position(
            |r| matches!(r, Row::Session { index, .. } if app.sessions[*index].title == "api"),
        )
        .unwrap();
    app.update(Msg::Tick, now());
    let buf = draw(&app, 200, 30);
    let line = &text(&buf)[usize::from(row_of(&buf, "● api "))];
    assert!(
        line.contains("● api  background: 2 agents, 1 shell"),
        "{line}"
    );
    let shown = screen(&buf);
    assert!(
        shown.contains("running: background: 2 agents, 1 shell"),
        "{shown}"
    );
    for w in [80u16, 60, 40] {
        let app = app_with(s.clone(), g.clone(), (w, 30));
        let buf = draw(&app, w, 30);
        let a = app.areas();
        let mut list = a.list_inner;
        list.width = list.width.min(a.divider.map_or(w, |d| d.x));
        let rows = region_text(&buf, list);
        let line = rows.lines().find(|l| l.contains("● api ")).unwrap();
        // shortened (or left out) for the title and the tool
        assert!(line.ends_with(" claude "), "width {w}: {line:?}");
        assert!(
            !line.contains("background") || line.contains("background: 2"),
            "width {w}: {line:?}"
        );
    }
    // any other detail of a running session stays out of the list
    s[0].status_detail = Some("startup".into());
    let app = app_with(s, g, (200, 30));
    let buf = draw(&app, 200, 30);
    let line = &text(&buf)[usize::from(row_of(&buf, "● api "))];
    assert!(!line.contains("startup"), "{line}");
}

/// A list row ends with the tool name, right-aligned; no age (the preview
/// has the times). Narrow rows shorten the title first and keep the tool
/// while there is room for it.
#[test]
fn list_rows_show_the_tool_and_no_age() {
    let (mut s, g) = sample_sessions();
    s[2].last_activity_at = Some(WALL0 - 20 * 3_600_000);
    s[4].last_activity_at = Some(WALL0 - 3 * 86_400_000);
    s[3].tool = crate::core::model::Tool::Shell;
    let is_age = |t: &str| {
        t.is_ascii()
            && t.len() >= 2
            && t[..t.len() - 1].bytes().all(|b| b.is_ascii_digit())
            && t.ends_with(['s', 'm', 'h', 'd'])
    };
    for w in [200u16, 120, 100, 80, 60, 40, 30, 24, 20] {
        let app = app_with(s.clone(), g.clone(), (w, 30));
        let buf = draw(&app, w, 30);
        let a = app.areas();
        let mut list = a.list_inner;
        list.width = list.width.min(a.divider.map_or(w, |d| d.x));
        let rows = region_text(&buf, list);
        for (row, line) in app.rows.iter().zip(rows.lines()) {
            let Row::Session { index, .. } = row else {
                continue;
            };
            let at = format!("width {w}: {line:?}\n{rows}");
            assert!(!line.split_whitespace().any(is_age), "an age in {at}");
            let tool = app.sessions[*index].tool.as_str();
            let lw = usize::from(list.width);
            if lw >= 24 {
                // right-aligned, one cell from the edge
                assert!(line.ends_with(&format!(" {tool} ")), "{at}");
                // a long title gives way, not the tool
                if app.sessions[*index].title.starts_with("a really long") {
                    assert!(line.contains("a really") && line.contains('…'), "{at}");
                }
            } else {
                assert!(!line.contains(&format!(" {tool} ")), "{at}");
            }
        }
    }
}

#[test]
fn collapsed_groups_keep_their_status_badges() {
    let mut app = sample_app((100, 30));
    key(&mut app, KeyCode::Down); // the work header
    key(&mut app, KeyCode::Char(' '));
    let buf = draw(&app, 100, 30);
    let s = screen(&buf);
    let y = row_of(&buf, "▸ work (3)");
    let line = &text(&buf)[usize::from(y)];
    assert!(line.contains("◉ 1 ● 1"), "{line}");
    let list_w = usize::from(app.areas().list.width);
    let list: Vec<String> = text(&buf)
        .iter()
        .map(|l| l.chars().take(list_w).collect())
        .collect();
    assert!(
        !list.iter().any(|l| l.contains("api")),
        "members hidden:\n{s}"
    );
    // the preview lists the members of the collapsed group
    assert!(s.contains("State         collapsed"), "{s}");
    assert!(s.contains("◉ api-tests"), "{s}");
    assert!(s.contains("expand"), "{s}");
    // on a not-selected row the badges keep their colours (glyph and
    // count, never bold: agent-deck's group summary)
    key(&mut app, KeyCode::Up);
    let buf = draw(&app, 100, 30);
    let y = row_of(&buf, "▸ work (3)");
    for (badge, c) in [("◉ 1", Color::Yellow), ("● 1", Color::Green)] {
        assert!(
            cells_of(&buf, y, badge)
                .iter()
                .all(|x| x.fg == c && !x.modifier.contains(Modifier::BOLD)),
            "{badge}"
        );
    }
}

#[test]
fn the_selection_is_a_bar_that_keeps_the_glyph_colour() {
    let mut app = sample_app((100, 30));
    key(&mut app, KeyCode::Down); // work header
    key(&mut app, KeyCode::Down); // api (running)
    let buf = draw(&app, 100, 30);
    let a = app.areas();
    let y = row_of(&buf, "├─ ● api ");
    assert_eq!(y, selected_y(&app));
    // no marker: the gutter stays blank, outside the bar
    assert_eq!(buf[(0, y)].symbol(), " ");
    assert!(!buf[(0, y)].modifier.contains(Modifier::REVERSED));
    let glyph_cell = cells_of(&buf, y, "●")[0];
    assert_eq!(glyph_cell.fg, Color::Green, "glyph keeps its colour");
    assert!(!glyph_cell.modifier.contains(Modifier::REVERSED));
    // from the title to the list's right edge: reverse video, default colours
    let title = cells_of(&buf, y, "api ");
    assert!(
        title
            .iter()
            .all(|c| c.modifier.contains(Modifier::REVERSED))
    );
    assert!(
        title
            .iter()
            .all(|c| c.fg == Color::Reset && c.bg == Color::Reset)
    );
    let last = &buf[(a.list.width - 1, y)];
    assert!(last.modifier.contains(Modifier::REVERSED));
    // the tool name in the bar is not coloured (no coloured block)
    assert!(
        cells_of(&buf, y, "claude")
            .iter()
            .all(|c| c.fg == Color::Reset)
    );
    // no other list row is highlighted
    for row in a.list_inner.y..a.list_inner.y + a.list_inner.height {
        if row == y {
            continue;
        }
        for x in 0..a.list.width {
            assert!(
                !buf[(x, row)].modifier.contains(Modifier::REVERSED),
                "row {row}:\n{}",
                screen(&buf)
            );
        }
    }
    // the selected title is bold in the bar (agent-deck's), whatever its
    // status ("api" runs; an idle one below)
    assert!(
        cells_of(&buf, y, "api ")[..3]
            .iter()
            .all(|c| c.modifier.contains(Modifier::BOLD))
    );
    // titles as agent-deck draws them: bold while working or waiting,
    // underlined after an error, others plain (changed deliberately: the
    // titles were bold for waiting and error)
    key(&mut app, KeyCode::Down); // api-tests
    key(&mut app, KeyCode::Down); // a really long … (idle)
    let buf = draw(&app, 100, 30);
    let sel = selected_y(&app);
    assert!(
        cells_of(&buf, sel, "a really")
            .iter()
            .all(|c| c.modifier.contains(Modifier::REVERSED | Modifier::BOLD))
    );
    for (title, m) in [
        ("api ", Modifier::BOLD),
        ("api-tests", Modifier::BOLD),
        ("日本語", Modifier::UNDERLINED),
        ("docs", Modifier::empty()),
    ] {
        let y = row_of(&buf, title);
        assert_ne!(y, sel, "{title}");
        // (the letters: not the space, not the cells a wide one covers)
        let cells = cells_of(&buf, y, title);
        let letters = cells.iter().filter(|c| !c.symbol().trim().is_empty());
        assert!(
            letters
                .clone()
                .all(|c| c.modifier == m && c.fg == Color::Reset),
            "{title}: {cells:?}"
        );
        assert!(letters.count() >= 3, "{title}");
    }
}

/// The text of a part of the screen, row by row.
fn region_text(buf: &Buffer, r: Rect) -> String {
    let mut out = String::new();
    for y in r.y..r.y + r.height {
        let mut skip = 0;
        for x in r.x..r.x + r.width {
            if skip > 0 {
                skip -= 1;
                continue;
            }
            let sym = buf[(x, y)].symbol();
            skip = width(sym).saturating_sub(1);
            out.push_str(sym);
        }
        out.push('\n');
    }
    out
}

/// Whether a cell is drawn as a key cap of the app's theme.
fn is_cap(app: &App, c: &ratatui::buffer::Cell) -> bool {
    let _palette = theme::apply(app.settings.theme);
    let cap = theme::key_chip();
    c.fg == cap.fg.unwrap_or(Color::Reset)
        && c.bg == cap.bg.unwrap_or(theme::base().bg.unwrap_or(Color::Reset))
        && c.modifier.contains(cap.add_modifier)
}

/// The footer's key chips as drawn, in groups (split at the separators):
/// (key, what it does). Chips are found by the key cap style, so a cut
/// chip or a cap without its word shows.
fn footer_groups(app: &App, buf: &Buffer) -> Vec<Vec<(String, String)>> {
    let y = buf.area.height - 1;
    // runs of cap / not-cap cells
    let mut runs: Vec<(bool, String)> = Vec::new();
    let mut skip = 0;
    for x in 0..buf.area.width {
        if skip > 0 {
            skip -= 1;
            continue;
        }
        let c = &buf[(x, y)];
        skip = width(c.symbol()).saturating_sub(1);
        let cap = is_cap(app, c);
        match runs.last_mut() {
            Some((k, s)) if *k == cap => s.push_str(c.symbol()),
            _ => runs.push((cap, c.symbol().to_string())),
        }
    }
    let mut groups: Vec<Vec<(String, String)>> = vec![Vec::new()];
    let mut key: Option<String> = None;
    for (cap, s) in runs {
        if cap {
            assert!(key.is_none(), "a key cap without its word: {s:?}");
            key = Some(s.trim().to_string());
            continue;
        }
        let mut parts = s.split('│');
        let word = parts.next().unwrap_or("").trim().to_string();
        if let Some(k) = key.take() {
            groups.last_mut().unwrap().push((k, word));
        } else {
            assert!(word.is_empty(), "a word without a key cap: {word:?}");
        }
        for rest in parts {
            assert!(rest.trim().is_empty(), "text after a separator: {rest:?}");
            groups.push(Vec::new());
        }
    }
    assert!(key.is_none(), "a key cap at the edge");
    groups.retain(|g| !g.is_empty());
    groups
}

/// The groups as "key label" strings (for readable expectations).
fn chip_words(groups: &[Vec<(String, String)>]) -> Vec<Vec<String>> {
    groups
        .iter()
        .map(|g| g.iter().map(|(k, l)| format!("{k} {l}")).collect())
        .collect()
}

/// The footer's chips (all groups) as "key label" strings.
fn footer_chips(app: &App, w: u16, h: u16) -> Vec<Vec<String>> {
    chip_words(&footer_groups(app, &draw(app, w, h)))
}

/// Main-screen states, each with a different kind of selection (built
/// fresh for every use: a key press changes the app).
/// A named way to build an app in some state.
type State = (&'static str, fn() -> App);

fn selection_states() -> Vec<State> {
    fn select_row(mut app: App, pick: impl Fn(&App, &Row) -> bool) -> App {
        let i = app
            .rows
            .iter()
            .position(|r| pick(&app, r))
            .unwrap_or_else(|| panic!("no such row:\n{}", screen(&draw(&app, 220, 30))));
        app.selected = i;
        app.update(Msg::Tick, now());
        app
    }
    fn select(app: App, title: &str) -> App {
        select_row(
            app,
            |a, r| matches!(r, Row::Session { index, .. } if a.sessions[*index].title == title),
        )
    }
    fn group_row(app: App, name: Option<&str>) -> App {
        select_row(
            app,
            |_, r| matches!(r, Row::Group { name: n, .. } if n.as_deref() == name),
        )
    }
    vec![
        ("group expanded", || {
            group_row(sample_app((220, 30)), Some("work"))
        }),
        ("group collapsed", || {
            let mut a = group_row(sample_app((220, 30)), Some("work"));
            key(&mut a, KeyCode::Char(' '));
            a
        }),
        ("ungrouped group", || group_row(sample_app((220, 30)), None)),
        ("group while filtering", || {
            let mut a = sample_app((220, 30));
            key(&mut a, KeyCode::Tab); // waiting: the work group and api-tests
            group_row(a, Some("work"))
        }),
        ("running", || select(sample_app((220, 30)), "api")),
        ("idle", || {
            select(
                sample_app((220, 30)),
                "a really long session title that cannot possibly fit in the list pane",
            )
        }),
        ("starting", || {
            let (mut s, g) = sample_sessions();
            s[2].status = Status::Starting;
            select(app_with(s, g, (220, 30)), &s_title(2))
        }),
        ("waiting, turn complete", || {
            select(sample_app((220, 30)), "api-tests")
        }),
        ("waiting, permission", || {
            let (mut s, g) = sample_sessions();
            s[1].status_detail = Some("permission_prompt".into());
            select(app_with(s, g, (220, 30)), "api-tests")
        }),
        ("stopped", || select(sample_app((220, 30)), "docs")),
        ("error", || {
            select(
                sample_app((220, 30)),
                "日本語のタイトルはとても長いです本当に長い",
            )
        }),
        // an error reported (by a hook) while its process still runs
        ("error, pane still live", || {
            let mut a = sample_app((220, 30));
            let p = pane("as-a4");
            a.snapshot
                .as_mut()
                .unwrap()
                .sessions
                .insert("as-a4".into(), p);
            select(a, "日本語のタイトルはとても長いです本当に長い")
        }),
        // its process exited; the pane is kept (remain-on-exit) until the
        // next pass reaps it
        ("error, pane dead", || {
            let mut a = sample_app((220, 30));
            let mut p = pane("as-a4");
            p.dead = true;
            p.dead_status = Some(1);
            a.snapshot
                .as_mut()
                .unwrap()
                .sessions
                .insert("as-a4".into(), p);
            select(a, "日本語のタイトルはとても長いです本当に長い")
        }),
        // a launch whose tmux session is not there yet
        ("starting, no pane yet", || {
            let (mut s, g) = sample_sessions();
            s[2].status = Status::Starting;
            let mut a = app_with(s, g, (220, 30));
            a.snapshot.as_mut().unwrap().sessions.remove("as-a3");
            select(a, &s_title(2))
        }),
        ("archived", || {
            let (mut s, g) = sample_sessions();
            s[4].archived_at = Some(WALL0 - 1_000);
            let mut a = app_with(s, g, (220, 30));
            key(&mut a, KeyCode::Char('A'));
            a.flash = None;
            select(a, "docs")
        }),
        ("running, busy", || {
            let mut a = select(sample_app((220, 30)), "api");
            a.pending.insert("a1".into(), "stopping".into());
            a
        }),
        ("stopped, busy", || {
            let mut a = select(sample_app((220, 30)), "docs");
            a.pending.insert("a5".into(), "starting".into());
            a
        }),
        ("empty list", || app_with(vec![], vec![], (220, 30))),
    ]
}

/// The title of `sample_sessions()[i]`.
fn s_title(i: usize) -> String {
    sample_sessions().0[i].title.clone()
}

/// The footer offers exactly what the selection can do, labelled for it;
/// the list's and the app's chips follow in their own groups.
#[test]
fn footer_offers_what_the_selection_can_do() {
    let list = ["/ filter", "⇥ status", "w waiting", "A archived"];
    let app_group = ["? keys", "q quit"];
    let session = |first: &[&str]| -> Vec<String> {
        first
            .iter()
            .chain(&[
                "n new",
                "c child",
                "R rename",
                "m move",
                "y copy name",
                "d delete",
            ])
            .map(|s| s.to_string())
            .collect()
    };
    let expect: Vec<(&str, Vec<String>)> = vec![
        (
            "group expanded",
            vec![
                "⏎ fold".into(),
                "n new session here".into(),
                "R rename group".into(),
                "d delete group".into(),
            ],
        ),
        (
            "group collapsed",
            vec![
                "⏎ expand".into(),
                "n new session here".into(),
                "R rename group".into(),
                "d delete group".into(),
            ],
        ),
        // the ungrouped sessions are no group that could be deleted; a
        // rename puts them into a new group
        (
            "ungrouped group",
            vec![
                "⏎ fold".into(),
                "n new session here".into(),
                "R rename group".into(),
            ],
        ),
        // groups stay expanded while filtering: no folding
        (
            "group while filtering",
            vec![
                "n new session here".into(),
                "R rename group".into(),
                "d delete group".into(),
            ],
        ),
        ("running", session(&["⏎ attach", "x stop", "r restart"])),
        ("idle", session(&["⏎ attach", "x stop", "r restart"])),
        ("starting", session(&["⏎ attach", "x stop", "r restart"])),
        (
            "waiting, turn complete",
            session(&["⏎ attach", "x stop", "r restart", "a ack"]),
        ),
        (
            "waiting, permission",
            session(&["⏎ attach", "x stop", "r restart"]),
        ),
        ("stopped", session(&["⏎ start+attach", "s start"])),
        ("error", session(&["⏎ start+attach", "s start"])),
        // a live pane: attached to whatever the status says (start would
        // be refused), stopped, restarted
        (
            "error, pane still live",
            session(&["⏎ attach", "x stop", "r restart"]),
        ),
        // a dead pane is no process: attach would be refused, start reaps it
        ("error, pane dead", session(&["⏎ start+attach", "s start"])),
        // nothing to attach to yet, and a start would be refused
        ("starting, no pane yet", session(&["x stop", "r restart"])),
        // archived: nothing can start it
        ("archived", session(&[])),
        // an action in flight: only what does not touch it (copying its
        // name only reads)
        (
            "running, busy",
            vec![
                "⏎ attach".into(),
                "n new".into(),
                "c child".into(),
                "R rename".into(),
                "m move".into(),
                "y copy name".into(),
            ],
        ),
        (
            "stopped, busy",
            vec![
                "n new".into(),
                "c child".into(),
                "R rename".into(),
                "m move".into(),
                "y copy name".into(),
            ],
        ),
        ("empty list", vec!["n new".into()]),
    ];
    let states = selection_states();
    assert_eq!(states.len(), expect.len());
    for ((name, make), (ename, want)) in states.iter().zip(&expect) {
        assert_eq!(name, ename);
        for theme in Theme::ALL {
            let mut app = make();
            app.settings.theme = theme;
            let got = footer_chips(&app, 220, 30);
            let mut list: Vec<String> = list.iter().map(|s| s.to_string()).collect();
            if *name == "empty list" {
                // nothing waits
                list.retain(|s| s != "w waiting");
            }
            let want = vec![
                want.clone(),
                list,
                app_group.iter().map(|s| s.to_string()).collect(),
            ];
            assert_eq!(
                got,
                want,
                "{name} ({}):\n{}",
                theme.name(),
                screen(&draw(&app, 220, 30))
            );
        }
    }
    // nothing waits: no "waiting" chip
    let (mut s, g) = sample_sessions();
    s[1].status = Status::Idle;
    let app = app_with(s, g, (220, 30));
    let got = footer_chips(&app, 220, 30);
    assert_eq!(got[1], ["/ filter", "⇥ status", "A archived"], "{got:?}");
}

/// What a key press did, as far as the selection's actions go: whether
/// it was taken (and what it asked for would be done by the core), or
/// refused / did nothing.
fn accepted(app: &mut App, cmd: Cmd) -> Result<(), String> {
    use crate::tui::app::{Action, ConfirmKind, Dialog, Effect, SessionKey};
    let Some(k) = app.keymap.keys(cmd).first().copied() else {
        return Err("unbound".into());
    };
    let state = |a: &App| {
        (
            a.mode.clone(),
            a.selected,
            a.collapsed.clone(),
            a.status_filter,
            a.show_archived,
        )
    };
    app.flash = None;
    let before = state(app);
    let fx = app.update(Msg::Key(k.event()), now());
    let after = state(app);
    let flash = app.flash.as_ref().map(|f| f.text.clone());
    // The core's rules (see core::manager): start refuses a live pane, an
    // open launch (a live status) and an archived session; attach needs a
    // live pane, whatever the status says (a dead one is refused); stop and
    // restart only do something to a running one (a restart of a stopped
    // one is a start); ack only changes a finished turn. Written out here
    // from the core, not with the app's own predicates.
    let session = |id: &str| app.session(&SessionKey::local(id)).unwrap().clone();
    let live_pane = |s: &Session| app.pane(&HostId::Local, s).is_some_and(|p| !p.dead);
    let running = |s: &Session| s.status.is_live() || live_pane(s);
    let startable = |s: &Session| !running(s) && s.archived_at.is_none();
    for e in &fx {
        let ok = match e {
            Effect::Run(r) => match &r.action {
                Action::Start(id) => startable(&session(id)),
                Action::Stop(id) => running(&session(id)),
                Action::Restart(id) => {
                    let s = session(id);
                    running(&s) && s.archived_at.is_none()
                }
                Action::Ack(id) => {
                    let s = session(id);
                    s.status == Status::Waiting
                        && s.status_detail.as_deref() == Some("turn-complete")
                }
                _ => true,
            },
            Effect::Attach(k) => live_pane(&session(&k.id)),
            _ => true,
        };
        if !ok {
            return Err(format!("the core would refuse or ignore {e:?}"));
        }
    }
    if let Mode::Dialog(Dialog::Confirm(c)) = &app.mode {
        if let ConfirmKind::StartAttach(SessionKey { id, .. }) = &c.kind {
            if !startable(&session(id)) {
                return Err(format!("starting {id} would be refused"));
            }
        }
    }
    if cmd == Cmd::NextWaiting {
        // (on the only waiting session it stays there)
        return match flash {
            Some(f) => Err(f),
            None => Ok(()),
        };
    }
    if fx.is_empty() && after == before {
        return Err(flash.unwrap_or_else(|| "nothing happened".into()));
    }
    Ok(())
}

/// The footer and the reducer agree: every chip's key is taken for the
/// selection, and what the selection can do is exactly what
/// `App::offers` (which the footer shows) says, for every action that
/// depends on it.
#[test]
fn every_footer_chip_is_taken_by_the_reducer() {
    use crate::tui::keys::{ACTIONS, Scope};
    let selection_cmds = [
        Cmd::Attach,
        Cmd::ToggleGroup,
        Cmd::Collapse,
        Cmd::Expand,
        Cmd::New,
        Cmd::NewChild,
        Cmd::Start,
        Cmd::Stop,
        Cmd::Restart,
        Cmd::Ack,
        Cmd::Delete,
        Cmd::Rename,
        Cmd::Move,
        Cmd::NextWaiting,
    ];
    let mut chips = 0;
    for (name, make) in selection_states() {
        for cmd in selection_cmds {
            let offered = make().offers(cmd);
            let got = accepted(&mut make(), cmd);
            assert_eq!(
                offered,
                got.is_ok(),
                "{name}: {} offered {offered}, pressed: {got:?}",
                cmd.id()
            );
        }
        // the chips on screen, pressed
        let app = make();
        for (key, label) in footer_groups(&app, &draw(&app, 220, 30)).concat() {
            let cmd = ACTIONS
                .iter()
                .filter(|d| d.scope == Scope::List)
                .find(|d| app.keymap.keys(d.cmd).iter().any(|k| k.label() == key))
                .unwrap_or_else(|| panic!("{name}: no action has the key {key}"))
                .cmd;
            if matches!(cmd, Cmd::Keys | Cmd::Quit) {
                continue;
            }
            let got = accepted(&mut make(), cmd);
            assert!(got.is_ok(), "{name}: {key} {label}: {got:?}");
            chips += 1;
        }
    }
    assert!(chips > 80, "{chips}");
}

/// A narrower footer drops whole chips, the least important first (each
/// group keeps its own order), keeps its groups apart, and keeps `keys`
/// and `quit` as long as anything is shown.
#[test]
fn footer_hints_degrade_by_importance() {
    let states = selection_states();
    let wanted = [
        "group expanded",
        "running",
        "stopped",
        "waiting, turn complete",
        "empty list",
    ];
    for (name, make) in states.iter().filter(|(n, _)| wanted.contains(n)) {
        for theme in Theme::ALL {
            let mut app = make();
            app.settings.theme = theme;
            // every chip the selection would show, by importance
            let all = bars::footer_hints(&app);
            let mut by_prio: Vec<String> = {
                let mut v: Vec<&bars::Hint> = all.iter().collect();
                v.sort_by_key(|h| h.prio);
                v.iter().map(|h| format!("{} {}", h.key, h.label)).collect()
            };
            let mut previous = usize::MAX;
            for w in [220u16, 160, 120, 100, 80, 60, 40, 30, 20, 12, 8] {
                app.update(Msg::Resize(w, 30), now());
                let buf = draw(&app, w, 30);
                let footer = text(&buf).last().unwrap().clone();
                let at = format!("{name} ({}) at {w}: {footer:?}", theme.name());
                assert!(!footer.contains('…'), "{at}");
                let groups = footer_groups(&app, &buf);
                let shown: Vec<String> = chip_words(&groups).concat();
                let n = shown.len();
                // whole chips only: each one is one of the selection's
                let mut sorted = shown.clone();
                sorted.sort();
                let mut first: Vec<String> = by_prio[..n].to_vec();
                first.sort();
                assert_eq!(sorted, first, "least important dropped first, {at}");
                assert!(n <= previous, "{at}");
                previous = n;
                // the groups in their order, each with a separator before
                // the next one, two spaces at least on each side
                assert_eq!(
                    footer.matches('│').count(),
                    groups.len().saturating_sub(1),
                    "{at}"
                );
                for (i, _) in footer.match_indices('│') {
                    assert!(footer[..i].ends_with("  "), "{at}");
                    assert!(footer[i + '│'.len_utf8()..].starts_with("  "), "{at}");
                }
                if n >= 1 {
                    assert!(shown.contains(&"? keys".to_string()), "{at}");
                }
                if n >= 2 {
                    assert!(shown.contains(&"q quit".to_string()), "{at}");
                    assert!(footer.trim_end().ends_with("quit"), "{at}");
                }
                match w {
                    220 => assert_eq!(n, all.len(), "{at}"),
                    20.. => assert!(n >= 2, "{at}"),
                    _ => {}
                }
                if w <= 40 {
                    assert!(n < 6, "{at}");
                }
            }
            by_prio.clear();
        }
    }
    // the order of importance, for a running session
    let (_, running) = states.iter().find(|(n, _)| *n == "running").unwrap();
    let mut app = running();
    let at = |app: &mut App, w: u16| {
        app.update(Msg::Resize(w, 30), now());
        footer_chips(app, w, 30)
    };
    assert_eq!(
        at(&mut app, 100),
        [
            vec!["⏎ attach", "x stop", "n new"],
            vec!["/ filter", "⇥ status", "w waiting"],
            vec!["? keys", "q quit"],
        ],
        "{}",
        screen(&draw(&app, 100, 30))
    );
    assert_eq!(
        at(&mut app, 60),
        [
            vec!["⏎ attach", "n new"],
            vec!["/ filter"],
            vec!["? keys", "q quit"]
        ]
    );
    assert_eq!(at(&mut app, 30), [vec!["? keys", "q quit"]]);
    assert_eq!(at(&mut app, 15), [vec!["? keys"]]);
    assert_eq!(at(&mut app, 8), Vec::<Vec<String>>::new());
}

/// The footer is the only row of key chips: the preview has none, a rule
/// separates the footer from the panes (the divider ends on it), and no
/// chip row sits right above another one.
#[test]
fn the_footer_sits_below_a_rule_and_no_chip_rows_touch() {
    for (name, make) in selection_states() {
        for theme in Theme::ALL {
            for (w, h) in [
                (165u16, 40u16),
                (120, 35),
                (100, 30),
                (80, 24),
                (60, 20),
                (40, 12),
                (80, 9),
            ] {
                let mut app = make();
                app.settings.theme = theme;
                app.update(Msg::Resize(w, h), now());
                let buf = draw(&app, w, h);
                let a = app.areas();
                let at = format!("{name} ({}) {w}x{h}:\n{}", theme.name(), screen(&buf));
                // the preview: information only
                if let Some(p) = a.preview {
                    for y in p.outer.y..p.outer.y + p.outer.height {
                        for x in p.outer.x..p.outer.x + p.outer.width {
                            assert!(!is_cap(&app, &buf[(x, y)]), "a key cap at {x},{y}: {at}");
                        }
                    }
                }
                let footer = a.footer.unwrap();
                let caps = |y: u16| (0..w).filter(|x| is_cap(&app, &buf[(*x, y)])).count();
                assert!(caps(footer.y) > 0, "{at}");
                // nothing but the rule right above the footer
                let Some(rule) = a.rule else {
                    assert!(h < layout::RULE_MIN_HEIGHT, "{at}");
                    // (agent-deck's selection bar looks like a key cap)
                    if theme == Theme::Terminal {
                        assert_eq!(caps(footer.y - 1), 0, "{at}");
                    }
                    continue;
                };
                assert_eq!(rule.y + 1, footer.y);
                let _palette = theme::apply(app.settings.theme);
                for x in 0..w {
                    let c = &buf[(x, rule.y)];
                    let junction = a.divider.is_some_and(|d| d.x == x);
                    assert_eq!(c.symbol(), if junction { "┴" } else { "─" }, "{x}: {at}");
                    assert_eq!(c.fg, theme::muted().fg.unwrap(), "{x}: {at}");
                }
                // the divider runs into the junction
                if let Some(d) = a.divider {
                    assert_eq!(buf[(d.x, rule.y - 1)].symbol(), "│", "{at}");
                }
            }
        }
    }
}

#[test]
fn no_color_keeps_states_distinguishable() {
    let mut app = sample_app((120, 30));
    app.settings.no_color = true;
    let buf = draw(&app, 120, 30);
    assert!(
        buf.content
            .iter()
            .all(|c| c.fg == Color::Reset && c.bg == Color::Reset)
    );
    let s = screen(&buf);
    // one glyph per status
    for g in ["◉", "●", "○", "■", "✕"] {
        assert!(s.contains(g), "{g}:\n{s}");
    }
    // attention: bold titles; the selection and chips: reverse video
    let y = row_of(&buf, "api-tests");
    assert!(
        cells_of(&buf, y, "api-tests")[0]
            .modifier
            .contains(Modifier::BOLD)
    );
    let y = selected_y(&app);
    assert!(
        cells_of(&buf, y, "日本語")[0]
            .modifier
            .contains(Modifier::REVERSED | Modifier::BOLD)
    );
    assert!(
        cells_of(&buf, 1, " All 5 ")[0]
            .modifier
            .contains(Modifier::REVERSED)
    );
    let y = buf.area.height - 1;
    assert!(
        cells_of(&buf, y, " q ")[0]
            .modifier
            .contains(Modifier::REVERSED)
    );
    // section titles stay bold
    assert!(
        cells_of(&buf, 2, "SESSIONS")[0]
            .modifier
            .contains(Modifier::BOLD)
    );
}

/// In the terminal theme the chrome uses only palette colours that read on
/// dark and on light backgrounds (no RGB, no 256-colour indices, no
/// black/white/grey or bright variants) and never sets a background
/// colour: whatever the terminal theme, the UI is drawn in its own colours.
#[test]
fn chrome_uses_only_theme_safe_palette_colours() {
    let mut states = vec![sample_app((150, 40))];
    let mut on_group = sample_app((150, 40));
    key(&mut on_group, KeyCode::Down);
    states.push(on_group);
    let mut filtered = sample_app((150, 40));
    key(&mut filtered, KeyCode::Tab);
    key(&mut filtered, KeyCode::Tab);
    states.push(filtered);
    for code in [KeyCode::Char('?'), KeyCode::Char('n'), KeyCode::Char('d')] {
        let mut a = sample_app((150, 40));
        key(&mut a, code);
        states.push(a);
    }
    let mut stopped = sample_app((150, 40));
    while stopped.selected_session().is_none_or(|x| x.title != "docs") {
        key(&mut stopped, KeyCode::Down);
    }
    states.push(stopped);
    for app in &mut states {
        assert_eq!(app.settings.theme, Theme::Terminal);
        for (w, h) in [(150u16, 40u16), (100, 30), (60, 20), (40, 10)] {
            app.update(Msg::Resize(w, h), now());
            let buf = draw(app, w, h);
            let body = app.areas().preview.map(|p| p.body);
            for y in 0..h {
                for x in 0..w {
                    if body.is_some_and(|b| b.contains(Position::new(x, y))) {
                        continue; // the captured pane keeps its own colours
                    }
                    let c = &buf[(x, y)];
                    assert!(
                        theme::ALLOWED_FG.contains(&c.fg),
                        "fg {:?} at {x},{y} ({w}x{h}):\n{}",
                        c.fg,
                        screen(&buf)
                    );
                    assert_eq!(c.bg, Color::Reset, "bg at {x},{y} ({w}x{h})");
                }
            }
        }
    }
}

/// Grep-style guard: no RGB or 256-colour index in the TUI sources (the
/// palette and the ANSI parser that reproduces a captured pane's own
/// colours aside), and the views name no colour at all: they draw with the
/// theme's styles (`Color::Reset` only to drop colours under `NO_COLOR`).
#[test]
fn no_rgb_or_indexed_colours_in_the_tui_sources() {
    let banned = [
        concat!("Color::", "Rgb"),
        concat!("Color::", "Indexed"),
        concat!("Color::", "from_"),
    ];
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/tui");
    let mut stack = vec![root.clone()];
    let mut checked = 0;
    while let Some(dir) = stack.pop() {
        for e in std::fs::read_dir(&dir).unwrap() {
            let path = e.unwrap().path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            let in_theme = path.parent().is_some_and(|d| d.ends_with("theme"));
            if !name.ends_with(".rs") || name == "ansi.rs" || name == "theme.rs" || in_theme {
                continue;
            }
            let src = std::fs::read_to_string(&path).unwrap();
            for b in banned {
                assert!(!src.contains(b), "{b} in {}", path.display());
            }
            checked += 1;
        }
    }
    assert!(checked >= 10, "only {checked} files checked");
    let views = ["view.rs", "view/bars.rs", "view/preview.rs", "view/keys.rs"];
    for v in views {
        let src = std::fs::read_to_string(root.join(v)).unwrap();
        let named = src.matches("Color::").count();
        let reset = src.matches("Color::Reset").count();
        assert_eq!(named, reset, "{v} names a colour: use the theme");
    }
}

#[test]
fn stopped_sessions_explain_themselves_and_offer_actions() {
    let (mut s, g) = sample_sessions();
    s[4].tool_session_id = Some("3f2a9c1e-0000-4000-8000-000000000000".into());
    s[4].tool_resumable = true;
    let mut app = app_with(s, g, (120, 40));
    while app.selected_session().is_none_or(|x| x.title != "docs") {
        key(&mut app, KeyCode::Down);
    }
    let buf = draw(&app, 120, 40);
    let s = screen(&buf);
    assert!(s.contains("docs  ■ stopped"), "{s}");
    assert!(
        s.contains("3f2a9c1e-0000-4000-8000-000000000000 · resumes on start"),
        "{s}"
    );
    assert!(
        s.contains("Not running · starting resumes conversation 3f2a9c1e"),
        "{s}"
    );
    // the actions are offered in the footer, not in the preview
    let footer = text(&draw(&app, 165, 40)).last().unwrap().clone();
    for action in ["⏎  start+attach", "s  start", "R  rename", "d  delete"] {
        assert!(footer.contains(action), "{action}: {footer}");
    }
    let preview = region_text(&buf, app.areas().preview.unwrap().outer);
    for gone in [
        "start and attach",
        "start in the background",
        "rename",
        "delete",
    ] {
        assert!(!preview.contains(gone), "{gone}:\n{s}");
    }
    // ten fields at this height: all of them, in order
    let p = app.areas().preview.unwrap();
    let labels: Vec<String> = text(&buf)
        [usize::from(p.header.y)..usize::from(p.header.y + p.header.height)]
        .iter()
        .map(|l| {
            l.chars()
                .skip(usize::from(p.header.x))
                .collect::<String>()
                .split("  ")
                .next()
                .unwrap_or("")
                .trim()
                .to_string()
        })
        .filter(|l| !l.is_empty())
        .collect();
    assert_eq!(
        labels[1..],
        [
            "Status",
            "Path",
            "Group",
            "Tool",
            "Account",
            "Session",
            "Conversation",
            "Activity",
            "Family"
        ],
        "{s}"
    );
}

/// An error reported while the process still runs (a live pane) is shown
/// as running: its live output, Enter attaches, nothing claims it would be
/// recovered or resumed on start. Once its pane is dead (kept by
/// remain-on-exit) it is an ended session again.
#[test]
fn an_error_with_a_live_pane_is_previewed_and_offered_as_running() {
    let (mut s, g) = sample_sessions();
    s[3].desired_running = true;
    s[3].status_detail = Some("api error: overloaded".into());
    s[3].tool_session_id = Some("3f2a9c1e-0000-4000-8000-000000000000".into());
    s[3].tool_resumable = true;
    let with_pane = |dead: bool| {
        let mut app = app_with(s.clone(), g.clone(), (165, 40));
        let mut p = pane("as-a4");
        p.dead = dead;
        app.snapshot
            .as_mut()
            .unwrap()
            .sessions
            .insert("as-a4".into(), p);
        app.update(Msg::Tick, now());
        assert_eq!(app.selected_session().unwrap().id, "a4");
        app.update(
            Msg::Preview(Box::new(PreviewUpdate {
                id: "a4".into(),
                result: Ok(crate::tui::ansi::parse("API Error: overloaded\n> _")),
                activity: 0,
                captured_at_ms: WALL0,
                lines: 30,
                recorded: false,
            })),
            now(),
        );
        app
    };
    let app = with_pane(false);
    let s = screen(&draw(&app, 165, 40));
    assert!(s.contains("api error: overloaded"), "{s}");
    assert!(s.contains("Output ") && s.contains(" live "), "{s}");
    assert!(s.contains("API Error: overloaded"), "{s}");
    for gone in [
        "Not running",
        "Ended with an error",
        "was running",
        "resumes on start",
    ] {
        assert!(!s.contains(gone), "{gone}:\n{s}");
    }
    let footer = text(&draw(&app, 165, 40)).last().unwrap().clone();
    for action in ["⏎  attach", "x  stop", "r  restart"] {
        assert!(footer.contains(action), "{action}: {footer}");
    }
    assert!(
        !footer.contains("start+attach") && !footer.contains("s  start"),
        "{footer}"
    );

    let app = with_pane(true);
    let s = screen(&draw(&app, 165, 40));
    assert!(s.contains("pane dead"), "{s}");
    assert!(s.contains("was running (v recovers)"), "{s}");
    assert!(s.contains("resumes on start"), "{s}");
    let footer = text(&draw(&app, 165, 40)).last().unwrap().clone();
    for action in ["⏎  start+attach", "s  start"] {
        assert!(footer.contains(action), "{action}: {footer}");
    }
    assert!(!footer.contains("stop"), "{footer}");
}

#[test]
fn a_long_title_never_pushes_the_status_out_of_the_preview() {
    let mut app = sample_app((100, 30));
    while app
        .selected_session()
        .is_none_or(|x| !x.title.starts_with("a really long"))
    {
        key(&mut app, KeyCode::Down);
    }
    let buf = draw(&app, 100, 30);
    let p = app.areas().preview.unwrap();
    let title = &text(&buf)[usize::from(p.header.y)];
    assert!(title.contains("a really long"), "{title}");
    assert!(title.contains("…  ○ idle"), "{title}");
}

#[test]
fn archived_sessions_count_while_they_are_listed() {
    let (mut s, g) = sample_sessions();
    s[4].archived_at = Some(WALL0 - 1_000); // docs, stopped
    let mut app = app_with(s, g, (120, 30));
    let lines = text(&draw(&app, 120, 30));
    assert!(lines[2].contains("SESSIONS 4 "), "{}", lines[2]);
    assert!(lines[1].contains(" All 4 "), "{}", lines[1]);
    key(&mut app, KeyCode::Char('A'));
    let lines = text(&draw(&app, 120, 30));
    assert!(lines[2].contains("SESSIONS 5 "), "{}", lines[2]);
    assert!(
        lines[1].contains(" All 5 ") && lines[1].contains("+archived"),
        "{}",
        lines[1]
    );
    // the stopped filter (Tab ×6) finds the archived one: the counts say so
    for _ in 0..6 {
        key(&mut app, KeyCode::Tab);
    }
    let lines = text(&draw(&app, 120, 30));
    assert!(lines[1].contains(" ■ stopped 1 "), "{}", lines[1]);
    assert!(lines[2].contains("SESSIONS 1/5 "), "{}", lines[2]);
    key(&mut app, KeyCode::Char('A'));
    let lines = text(&draw(&app, 120, 30));
    assert!(lines[1].contains(" ■ stopped 0 "), "{}", lines[1]);
    assert!(lines[2].contains("SESSIONS 0/4 "), "{}", lines[2]);
}

/// The top border of the dialog shown, from its left corner to its right
/// one (the screen behind it cut off); `None` without a dialog.
fn popup_frame_top(buf: &Buffer) -> Option<String> {
    let l = text(buf).into_iter().find(|l| l.contains('┏'))?;
    let from = l.find('┏')?;
    let l = &l[from..];
    Some(match l.rfind('┓') {
        Some(to) => l[..to + '┓'.len_utf8()].to_string(),
        None => l.to_string(),
    })
}

/// A dialog's title leaves at least two cells of the border before the
/// right corner (the room it is given is the dialog's width less six),
/// after a space.
fn leaves_two_border_cells(top: &str) -> bool {
    let Some(rest) = top.strip_suffix('┓') else {
        return false;
    };
    let before = rest.trim_end_matches('━');
    rest.chars().count() - before.chars().count() >= 2 && before.ends_with(' ')
}

/// The rows inside the first popup frame on screen (between its borders).
fn popup_rows(buf: &Buffer) -> Vec<String> {
    let (x0, y0) = find(buf, "┏").expect("a popup");
    let x1 = (x0 + 1..buf.area.width)
        .find(|x| buf[(*x, y0)].symbol() == "┓")
        .expect("its right corner");
    (y0 + 1..buf.area.height)
        .take_while(|y| buf[(x0, *y)].symbol() == "┃")
        .map(|y| {
            let mut line = String::new();
            let mut skip = 0;
            for x in x0 + 1..x1 {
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

/// The keybinding screen's row of an action (found by its id at the end).
fn keys_row<'a>(rows: &'a [String], id: &str) -> &'a String {
    rows.iter()
        .find(|l| {
            let t = l.trim_end();
            t.ends_with(&format!(" {id}")) || t.ends_with(&format!("* {id}"))
        })
        .unwrap_or_else(|| panic!("no row for {id}:\n{}", rows.join("\n")))
}

/// Every key that does something on the main screen is the key of an
/// action (and so on the keybinding screen), and every key of an action
/// does something. The keys are found by pressing each one in a few
/// states, not from a list. The keybinding screen shows every action with
/// each of its keys.
#[test]
fn every_working_key_is_on_the_keys_screen() {
    use crate::tui::keys::{ACTIONS, Key, Keymap, Scope};
    let none = KeyModifiers::NONE;
    let mut keys: Vec<KeyEvent> = (' '..='~')
        .map(|c| KeyEvent::new(KeyCode::Char(c), none))
        .collect();
    for c in 'a'..='z' {
        keys.push(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
    }
    for code in [
        KeyCode::Enter,
        KeyCode::Esc,
        KeyCode::Tab,
        KeyCode::BackTab,
        KeyCode::Up,
        KeyCode::Down,
        KeyCode::Left,
        KeyCode::Right,
        KeyCode::Home,
        KeyCode::End,
        KeyCode::PageUp,
        KeyCode::PageDown,
        KeyCode::Delete,
        KeyCode::Backspace,
        KeyCode::Insert,
        KeyCode::F(1),
        KeyCode::F(5),
    ] {
        keys.push(KeyEvent::new(code, none));
    }
    // states: a session in the middle of the list, an expanded and a
    // collapsed group header, a status filter on
    let states: [fn() -> App; 5] = [
        || {
            let mut a = sample_app((120, 40));
            key(&mut a, KeyCode::Down);
            key(&mut a, KeyCode::Down);
            a
        },
        // another machine of [hosts] (its keys act only then)
        || {
            let mut a = sample_app((120, 40));
            a.add_remote(
                "nugget",
                "nugget",
                crate::core::api::GroupSelection::Nothing,
                None,
            );
            a
        },
        || {
            let mut a = sample_app((120, 40));
            key(&mut a, KeyCode::Down);
            a
        },
        || {
            let mut a = sample_app((120, 40));
            key(&mut a, KeyCode::Down);
            key(&mut a, KeyCode::Char(' '));
            a
        },
        || {
            let mut a = sample_app((120, 40));
            key(&mut a, KeyCode::Tab);
            a
        },
    ];
    type Seen = (
        Mode,
        usize,
        String,
        Option<Status>,
        bool,
        Vec<Option<String>>,
        Option<String>,
    );
    let seen = |a: &App| -> Seen {
        let mut collapsed: Vec<Option<String>> = a.collapsed.iter().cloned().collect();
        collapsed.sort();
        (
            a.mode.clone(),
            a.selected,
            a.filter.clone(),
            a.status_filter,
            a.show_archived,
            collapsed,
            a.flash.as_ref().map(|f| f.text.clone()),
        )
    };
    let working: Vec<Key> = keys
        .iter()
        .filter(|k| {
            states.iter().any(|make| {
                let mut a = make();
                let before = seen(&a);
                let fx = a.update(Msg::Key(**k), now());
                !fx.is_empty() || seen(&a) != before
            })
        })
        .map(Key::from_event)
        .collect();
    let km = Keymap::default();
    for k in &working {
        assert!(
            km.lookup(Scope::Everywhere, *k).is_some() || km.lookup(Scope::List, *k).is_some(),
            "{} does something but is no action's key",
            k.config_string()
        );
    }
    let mut checked = 0;
    for d in ACTIONS.iter().filter(|d| d.scope == Scope::List) {
        for k in km.keys(d.cmd) {
            assert!(
                working.contains(k),
                "{} ({}) does nothing",
                k.config_string(),
                d.id
            );
            checked += 1;
        }
    }
    assert!(checked > 30, "{checked}");
    for k in ["a", "A", "v", "c", "w", "/", "?"] {
        assert!(working.contains(&Key::parse(k).unwrap()), "{k}");
    }
    // the keybinding screen: one row per action with all of its keys
    // (those for other machines without [hosts]: none)
    let mut app = sample_app((120, 60));
    key(&mut app, KeyCode::Char('?'));
    let rows = popup_rows(&draw(&app, 120, 70));
    for id in ["connect", "host_groups"] {
        assert!(
            !rows
                .iter()
                .any(|r| r.trim_end().ends_with(&format!(" {id}"))),
            "{id}"
        );
    }
    let mut app = sample_app((120, 60));
    app.add_remote(
        "nugget",
        "nugget",
        crate::core::api::GroupSelection::Nothing,
        None,
    );
    key(&mut app, KeyCode::Char('?'));
    let rows = popup_rows(&draw(&app, 120, 70));
    for d in &ACTIONS {
        let row = keys_row(&rows, d.id);
        assert!(row.contains(d.label), "{}: {row}", d.id);
        for k in km.keys(d.cmd) {
            assert!(
                row.contains(&format!(" {} ", k.label())),
                "{}: {} missing in {row}",
                d.id,
                k.label()
            );
        }
    }
    for title in crate::tui::keys::Section::ALL.map(crate::tui::keys::Section::title) {
        assert!(rows.iter().any(|r| r.contains(title)), "{title}");
    }
}

/// The view with a keymap from `[keys]` TOML.
fn with_keys(mut app: App, text: &str) -> App {
    let t: std::collections::BTreeMap<String, toml::Value> = toml::from_str(text).unwrap();
    app.set_keymap(crate::tui::keys::Keymap::from_config(&t));
    app.flash = None;
    app
}

#[test]
fn rebound_keys_show_in_the_chips_and_unbound_ones_leave_no_hole() {
    let keys = r#"
new = "N"
restart = "ctrl+r"
keys = "f1"
ack = ""
new_child = ""
"#;
    // api-tests: running, with a finished turn to acknowledge
    let select = |mut app: App, title: &str| {
        while app.selected_session().is_none_or(|x| x.title != title) {
            key(&mut app, KeyCode::Down);
        }
        app
    };
    let app = select(with_keys(sample_app((220, 30)), keys), "api-tests");
    let buf = draw(&app, 220, 30);
    let footer = text(&buf).last().unwrap().clone();
    assert!(footer.contains(" N  new"), "{footer}");
    assert!(footer.contains(" ^r  restart"), "{footer}");
    assert!(footer.contains(" F1  keys"), "{footer}");
    assert!(
        !footer.contains(" n  new") && !footer.contains(" ?  keys"),
        "{footer}"
    );
    let words: Vec<&str> = footer.split_whitespace().collect();
    assert!(
        !words.contains(&"ack") && !words.contains(&"child"),
        "{footer}"
    );
    // no gap where the hidden chips were
    assert!(
        footer.contains(" ^r  restart   N  new   R  rename"),
        "{footer}"
    );
    assert!(footer.contains(" d  delete  │   /  filter"), "{footer}");
    // the chip is a key cap (reverse video)
    let y = buf.area.height - 1;
    assert!(
        cells_of(&buf, y, " ^r ")
            .iter()
            .all(|c| c.modifier.contains(Modifier::REVERSED))
    );
    // the same with the defaults, for comparison
    let app = select(sample_app((220, 30)), "api-tests");
    let footer = text(&draw(&app, 220, 30)).last().unwrap().clone();
    assert!(
        footer.contains(" r  restart   a  ack   n  new   c  child   R  rename"),
        "{footer}"
    );

    // a stopped session's footer follows too; the preview has no key caps
    let app = select(with_keys(sample_app((120, 40)), keys), "docs");
    let buf = draw(&app, 120, 40);
    let footer = text(&buf).last().unwrap().clone();
    assert!(
        footer.contains(" ⏎  start+attach   s  start   N  new"),
        "{footer}"
    );
    let p = app.areas().preview.unwrap().outer;
    assert!(!region_text(&buf, p).contains("new child session"));
    for y in p.y..p.y + p.height {
        for x in p.x..p.x + p.width {
            assert!(!is_cap(&app, &buf[(x, y)]), "{x},{y}:\n{}", screen(&buf));
        }
    }
    // a group's actions too
    let mut app = with_keys(sample_app((120, 40)), keys);
    key(&mut app, KeyCode::Down); // the work group
    let footer = text(&draw(&app, 120, 40)).last().unwrap().clone();
    assert!(footer.contains(" N  new session here"), "{footer}");
    // without Enter a group folds with its other key, a session has no
    // attach chip
    let mut app = with_keys(sample_app((120, 40)), "attach = \"\"");
    let footer = text(&draw(&app, 120, 40)).last().unwrap().clone();
    assert!(
        !footer.contains("attach") && !footer.contains('⏎'),
        "{footer}"
    );
    key(&mut app, KeyCode::Down); // the work group
    let footer = text(&draw(&app, 120, 40)).last().unwrap().clone();
    assert!(
        footer.starts_with("  Space  fold   n  new session here"),
        "{footer}"
    );
    // the keys screen shows the unbound ones (marked as changed)
    let mut app = with_keys(sample_app((120, 60)), keys);
    key(&mut app, KeyCode::F(1));
    let rows = popup_rows(&draw(&app, 120, 70));
    let ack = keys_row(&rows, "ack");
    assert!(ack.contains("unbound") && ack.contains("* ack"), "{ack}");
    assert!(keys_row(&rows, "restart").contains(" ^r "));
    assert!(!keys_row(&rows, "stop").contains('*'));
}

#[test]
fn hints_in_sentences_follow_the_keymap() {
    use crate::core::recover::RecoverSummary;
    // the empty list names the new key, or nothing
    let s = screen(&draw(
        &with_keys(app_with(vec![], vec![], (100, 20)), "new = \"N\""),
        100,
        20,
    ));
    assert!(s.contains("Press N to create one."), "{s}");
    let s = screen(&draw(
        &with_keys(app_with(vec![], vec![], (100, 20)), "new = \"\""),
        100,
        20,
    ));
    assert!(
        s.contains("No sessions yet.") && !s.contains("Press"),
        "{s}"
    );
    // the filter chips: the clear key, or nothing
    let mut app = with_keys(sample_app((120, 30)), "clear_filters = \"f4\"");
    key(&mut app, KeyCode::Tab);
    assert!(text(&draw(&app, 120, 30))[1].contains("F4 clears"));
    let mut app = with_keys(sample_app((120, 30)), "clear_filters = \"\"");
    key(&mut app, KeyCode::Tab);
    assert!(!text(&draw(&app, 120, 30))[1].contains("clears"));
    // the filter input's own hint
    let mut app = with_keys(sample_app((120, 30)), "filter_keep = \"f2\"");
    key(&mut app, KeyCode::Char('/'));
    let footer = text(&draw(&app, 120, 30)).last().unwrap().clone();
    assert!(footer.contains("F2 keep · Esc clear"), "{footer}");
    // the recover banner and the preview's "was running"
    let banner = |keys: &str| {
        let mut app = with_keys(sample_app((150, 30)), keys);
        let (mut s, g) = sample_sessions();
        s[4].desired_running = true;
        app.update(
            Msg::Status(Box::new(StatusUpdate {
                sessions: Some(s),
                groups: Some(g),
                elapsed: Duration::from_millis(1),
                recover: Some(RecoverSummary {
                    count: 1,
                    after_server_exit: true,
                }),
                ..StatusUpdate::default()
            })),
            now(),
        );
        while app.selected_session().is_none_or(|x| x.title != "docs") {
            key(&mut app, KeyCode::Down);
        }
        screen(&draw(&app, 150, 30))
    };
    let s = banner("recover = \"F9\"");
    assert!(s.contains("— press F9 to recover"), "{s}");
    assert!(s.contains("was running (F9 recovers)"), "{s}");
    let s = banner("recover = \"\"");
    assert!(
        s.contains("running before the last server exit") && !s.contains("press"),
        "{s}"
    );
    assert!(s.contains("was running") && !s.contains("recovers)"), "{s}");
}

#[test]
fn the_keys_screen_lists_problems_and_renders_at_every_size() {
    let keys = "qiut = \"q\"\nstop = \"bogus\"\nack = \"\"\n";
    let mut app = with_keys(sample_app((120, 40)), keys);
    // marked in the header while they last
    let top = &text(&draw(&app, 120, 40))[0];
    assert!(top.contains("tmux ✓ · ⚠ [keys]"), "{top}");
    let top = &text(&draw(&sample_app((120, 40)), 120, 40))[0];
    assert!(!top.contains("[keys]"), "{top}");
    let top = &text(&draw(&app, 40, 10))[0];
    assert!(top.contains("⚠ [keys]"), "kept when narrow: {top}");
    key(&mut app, KeyCode::Char('?'));
    let rows = popup_rows(&draw(&app, 120, 40));
    assert!(
        rows[0].contains("⚠ 3 problems in [keys] of the config file:"),
        "{rows:?}"
    );
    assert!(rows[1].contains("'qiut' is not an action (did you mean 'quit'?)"));
    assert!(rows[2].contains("stop: 'bogus' is not a key"), "{rows:?}");
    // every state of the screen, at every size: no panic, the frame intact
    let mut states = Vec::new();
    let plain = |c: KeyCode| KeyEvent::new(c, KeyModifiers::NONE);
    for steps in [
        vec![],
        vec![plain(KeyCode::Enter)],
        vec![plain(KeyCode::Tab)],
        vec![plain(KeyCode::Enter), plain(KeyCode::Char('k'))],
        vec![plain(KeyCode::Char('x'))],
        vec![KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL)],
        vec![plain(KeyCode::Backspace)],
        vec![plain(KeyCode::End), plain(KeyCode::Backspace)],
    ] {
        for keys in ["", keys] {
            let mut a = with_keys(sample_app((80, 24)), keys);
            key(&mut a, KeyCode::Char('?'));
            for k in &steps {
                a.update(Msg::Key(*k), now());
            }
            assert!(matches!(a.mode, Mode::Keys(_)));
            states.push(a);
        }
    }
    for app in &mut states {
        for w in [1u16, 2, 5, 12, 20, 33, 40, 59, 60, 61, 70, 89, 90, 91, 120] {
            for h in [1u16, 2, 3, 4, 5, 6, 8, 11, 12, 13, 20, 35, 60] {
                app.update(Msg::Resize(w, h), now());
                let buf = draw(app, w, h);
                if w >= 3 {
                    assert!(buf.content.iter().any(|c| c.symbol() != " "), "{w}x{h}");
                }
                if w >= 4 && h >= 4 {
                    let rows = popup_rows(&buf);
                    let inner = usize::from(w.min(90) - 2);
                    for r in &rows {
                        assert!(width(r) <= inner, "{w}x{h}: {r:?}");
                    }
                }
            }
        }
    }
}

/// [`wrap`] never makes a line wider than asked (ratatui's word wrapper
/// does, and its paragraph then writes past its area), and keeps every
/// visible cluster that fits a line at all, in order.
#[test]
fn wrap_never_exceeds_the_width_and_keeps_the_text() {
    use unicode_segmentation::UnicodeSegmentation;
    let corpus = [
        "No sessions in group '日本'.",
        "Delete '日本語のタイトルはとても長いです本当に長い'? Its data is removed.",
        "ｶﾞｷﾞｸﾞｹﾞｺﾞ halfwidth ｶﾞ",
        "🚀👨‍👩‍👧🇩🇪❤️ emoji and more emoji 🚀🚀🚀",
        "plain words of various lengths, a verylongwordthatneverends and short",
        "   indented text that wraps around",
        "",
        "   ",
        "e\u{301}\u{302}\u{303} combining \u{200b}zero\u{200b}width",
        "tab\tand\u{1b}[31m escape",
    ];
    let visible = |s: &str, w: usize| -> String {
        s.graphemes(true)
            .filter(|g| !g.contains(char::is_control) && !g.chars().all(char::is_whitespace))
            .filter(|g| width(g) <= w)
            .collect()
    };
    for s in corpus {
        for w in 0..=40usize {
            let styled = Line::from(vec![Span::styled(s, theme::key()), Span::raw(" tail")]);
            for input in [Line::from(s), styled] {
                let lines = wrap(std::slice::from_ref(&input), w);
                assert!(!lines.is_empty(), "{s:?} at {w}");
                let mut all = String::new();
                for l in &lines {
                    let t: String = l.spans.iter().map(|sp| sp.content.as_ref()).collect();
                    assert!(width(&t) <= w, "{s:?} at {w}: {t:?}");
                    all.push_str(&t);
                }
                let want: String = input.spans.iter().map(|sp| sp.content.as_ref()).collect();
                assert_eq!(
                    visible(&all, w),
                    visible(&want, w),
                    "{s:?} at {w}: {lines:?}"
                );
            }
        }
    }
    // clusters split across two spans of one style stay apart: joined
    // ("❤" + VS16) they would be wider than measured
    let split = Line::from(vec![Span::raw("ab❤"), Span::raw("\u{fe0f}cd ❤")]);
    for w in 0..10usize {
        for l in wrap(std::slice::from_ref(&split), w) {
            // as ratatui lays a line out: span by span
            let laid: usize = l.spans.iter().map(|sp| width(&sp.content)).sum();
            assert!(laid <= w, "{w}: {l:?}");
        }
    }
    // styles survive the wrapping
    let l = wrap(
        &[Line::from(vec![
            Span::raw("Press "),
            Span::styled("n", theme::key()),
            Span::raw(" to create one."),
        ])],
        8,
    );
    let n = l
        .iter()
        .flat_map(|l| l.spans.iter())
        .find(|s| s.content == "n")
        .unwrap();
    assert_eq!(n.style, theme::key());
}

/// A confirm dialog keeps its buttons on a fixed bottom row and its text
/// inside its borders, however long (or wide) the title in its message.
#[test]
fn confirm_dialogs_keep_their_buttons_and_borders() {
    let titles = [
        "日本語のタイトルはとても長いです本当に長い日本語のタイトルはとても長いです本当に長い"
            .to_string(),
        "ｶﾞ".repeat(60),
        "🚀".repeat(70),
        "word ".repeat(40).trim().to_string(),
        "x".repeat(200),
        "a 日本 b 日本語 c ｶﾞｶﾞ d 🚀🚀 e".repeat(5),
    ];
    for t in &titles {
        for w in [10u16, 14, 20, 33, 40, 57, 58, 59, 60, 61, 62, 63, 80, 101] {
            for h in [5u16, 7, 9, 12, 30] {
                let mut app = app_with(vec![sess("x", t, None, Status::Idle)], vec![], (w, h));
                key(&mut app, KeyCode::Char('d'));
                assert!(
                    matches!(app.mode, Mode::Dialog(crate::tui::app::Dialog::Confirm(_))),
                    "no confirm dialog"
                );
                let buf = draw(&app, w, h);
                let s = screen(&buf);
                let r = popup_rect(&buf).unwrap_or_else(|| panic!("{w}x{h}: no frame:\n{s}"));
                assert!(r.width <= 62 && r.width <= w && r.height <= h, "{w}x{h}");
                for y in r.y + 1..r.y + r.height - 1 {
                    for x in [r.x, r.x + r.width - 1] {
                        assert_eq!(buf[(x, y)].symbol(), "┃", "{w}x{h} ({x},{y}):\n{s}");
                    }
                }
                // the buttons: the last row with something on it
                let rows = popup_rows(&buf);
                if r.height >= 3 && r.width >= 14 {
                    let last = rows.iter().rev().find(|l| !l.trim().is_empty());
                    assert!(
                        last.is_some_and(|l| l.contains("[Y]es   [n]o")),
                        "{w}x{h}:\n{s}"
                    );
                }
                if h >= 30 && w >= 40 {
                    // a full message: its last word is there
                    assert!(s.contains("removed."), "{w}x{h}:\n{s}");
                }
            }
        }
    }
}

/// ratatui's `Wrap` can write past its area (see [`wrap`]): the TUI wraps
/// text itself, everywhere.
#[test]
fn no_ratatui_word_wrap_in_the_tui_sources() {
    let banned = concat!(".wrap", "(");
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/tui");
    let mut stack = vec![root];
    let mut checked = 0;
    while let Some(dir) = stack.pop() {
        for e in std::fs::read_dir(&dir).unwrap() {
            let path = e.unwrap().path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|x| x == "rs") {
                let src = std::fs::read_to_string(&path).unwrap();
                assert!(!src.contains(banned), "{banned} in {}", path.display());
                checked += 1;
            }
        }
    }
    assert!(checked >= 10, "only {checked} files checked");
}

// ----- the agent-deck theme --------------------------------------------------

/// `app`, drawn in the agent-deck theme.
fn deck(mut app: App) -> App {
    app.settings.theme = Theme::AgentDeck;
    app
}

/// A live capture of session `id`'s pane.
fn capture(app: &mut App, id: &str, text: &str) {
    app.update(
        Msg::Preview(Box::new(PreviewUpdate {
            id: id.into(),
            result: Ok(crate::tui::ansi::parse(text)),
            activity: 0,
            captured_at_ms: WALL0,
            lines: 20,
            recorded: false,
        })),
        now(),
    );
}

/// What the agent-deck tests draw, by name: the main screen with a live
/// session selected (its pane captured in colour), a group, a status
/// filter, a stopped session, the keybinding screen and the dialogs.
fn deck_states() -> Vec<(&'static str, App)> {
    let state = |name: &'static str, keys: &[KeyCode]| {
        let mut a = deck(sample_app((120, 35)));
        capture(
            &mut a,
            "a1",
            "\u{1b}[32m> working\u{1b}[0m on it\n\u{1b}[1;38;2;255;0;0mred\u{1b}[0m",
        );
        for k in keys {
            key(&mut a, *k);
        }
        (name, a)
    };
    let mut states = vec![
        state("main", &[KeyCode::Down, KeyCode::Down]),
        state("group", &[KeyCode::Down]),
        state("filter", &[KeyCode::Tab, KeyCode::Tab]),
        state("keys", &[KeyCode::Char('?')]),
        state(
            "keys, a row down",
            &[KeyCode::Char('?'), KeyCode::Down, KeyCode::Down],
        ),
        state("new", &[KeyCode::Char('n')]),
        state("delete", &[KeyCode::Char('d')]),
        state(
            "rename",
            &[KeyCode::Down, KeyCode::Down, KeyCode::Char('R')],
        ),
    ];
    let (_, mut stopped) = state("stopped", &[]);
    while stopped.selected_session().is_none_or(|x| x.title != "docs") {
        key(&mut stopped, KeyCode::Down);
    }
    states.push(("stopped", stopped));
    states
}

/// The first popup frame on screen.
fn popup_rect(buf: &Buffer) -> Option<Rect> {
    let (x0, y0) = find(buf, "┏")?;
    let x1 = (x0 + 1..buf.area.width).find(|x| buf[(*x, y0)].symbol() == "┓")?;
    let y1 = (y0 + 1..buf.area.height).find(|y| buf[(x0, *y)].symbol() == "┗")?;
    Some(Rect::new(x0, y0, x1 - x0 + 1, y1 - y0 + 1))
}

/// The cells of the chrome: not the captured pane (outside a popup), not
/// the cells a wide character covers (the terminal draws it over them).
fn chrome_cells(app: &App, buf: &Buffer) -> Vec<(u16, u16)> {
    let body = app.areas().preview.map(|p| p.body);
    let popup = popup_rect(buf);
    let mut out = Vec::new();
    for y in 0..buf.area.height {
        let mut skip = 0;
        for x in 0..buf.area.width {
            if skip > 0 {
                skip -= 1;
                continue;
            }
            skip = width(buf[(x, y)].symbol()).saturating_sub(1);
            let at = Position::new(x, y);
            if body.is_some_and(|b| b.contains(at)) && !popup.is_some_and(|p| p.contains(at)) {
                continue;
            }
            out.push((x, y));
        }
    }
    out
}

/// In the agent-deck theme every cell of the chrome, popups included, has
/// its foreground and background from the palette (nothing is left to the
/// terminal's colours); text reads on what it is drawn on (WCAG AA, 4.5),
/// the status glyphs as graphics (3); popups are filled with the surface.
#[test]
fn agent_deck_draws_every_cell_from_its_palette() {
    use crate::tui::theme::{AGENT_DECK, colours, contrast, tokyo_night};
    let palette = colours(&AGENT_DECK);
    let glyphs = ["⟳", "●", "◉", "○", "■", "✕"];
    let mut popups = 0;
    for (name, mut app) in deck_states() {
        for (w, h) in [(120u16, 35u16), (60, 20), (40, 12)] {
            app.update(Msg::Resize(w, h), now());
            let buf = draw(&app, w, h);
            let popup = popup_rect(&buf);
            popups += usize::from(popup.is_some());
            let at = |x: u16, y: u16| format!("{name} {w}x{h} at {x},{y}:\n{}", screen(&buf));
            let open = matches!(app.mode, Mode::Keys(_) | Mode::Dialog(_));
            for (x, y) in chrome_cells(&app, &buf) {
                let c = &buf[(x, y)];
                if open && !popup.is_some_and(|p| p.contains(Position::new(x, y))) {
                    // behind the popup: the backdrop only (inactive, so
                    // dimmer than text has to be)
                    assert_eq!(
                        (c.fg, c.bg, c.modifier),
                        (
                            tokyo_night::DIM,
                            tokyo_night::SURFACE_DARK,
                            Modifier::empty()
                        ),
                        "backdrop, {}",
                        at(x, y)
                    );
                    continue;
                }
                assert!(palette.contains(&c.fg), "fg {:?}, {}", c.fg, at(x, y));
                assert!(palette.contains(&c.bg), "bg {:?}, {}", c.bg, at(x, y));
                assert!(
                    !c.modifier.intersects(Modifier::REVERSED | Modifier::DIM),
                    "{:?}, {}",
                    c.modifier,
                    at(x, y)
                );
                let sym = c.symbol();
                let ratio = contrast(c.fg, c.bg).unwrap();
                if sym.chars().any(char::is_alphanumeric) {
                    assert!(ratio >= 4.5, "{sym:?} {ratio:.2}, {}", at(x, y));
                } else if glyphs.contains(&sym) {
                    assert!(ratio >= 3.0, "{sym:?} {ratio:.2}, {}", at(x, y));
                }
                if popup.is_some_and(|p| p.contains(Position::new(x, y))) {
                    assert_ne!(c.bg, tokyo_night::BG, "popup not filled, {}", at(x, y));
                }
            }
            if let Some(p) = popup {
                assert_eq!(buf[(p.x, p.y)].bg, tokyo_night::SURFACE);
            }
        }
    }
    assert!(popups >= 10, "{popups} popups drawn");
}

/// The roles, where agent-deck has them: the selection bar, key caps,
/// chips, group names, tool names, the header.
#[test]
fn agent_deck_selection_chips_and_names() {
    use crate::tui::theme::tokyo_night::*;
    let mut app = deck(sample_app((120, 35)));
    key(&mut app, KeyCode::Down); // work header
    key(&mut app, KeyCode::Down); // api (running)
    let buf = draw(&app, 120, 35);
    let a = app.areas();
    let y = row_of(&buf, "├─ ● api ");
    // the gutter (blank: no marker), the guide and the glyph stay on the
    // background
    let (gutter, guide) = (&buf[(0, y)], &buf[(1, y)]);
    assert_eq!((gutter.symbol(), gutter.bg), (" ", BG));
    assert_eq!((guide.fg, guide.bg), (TEXT, BG));
    let glyph_cell = cells_of(&buf, y, "●")[0];
    assert_eq!((glyph_cell.fg, glyph_cell.bg), (GREEN, BG));
    // the bar: dark text on the accent, up to the list's right edge, the
    // tool name included
    for c in cells_of(&buf, y, "api ")
        .into_iter()
        .chain(cells_of(&buf, y, "claude"))
    {
        assert_eq!((c.fg, c.bg), (BG, ACCENT));
    }
    assert_eq!(buf[(a.list.width - 1, y)].bg, ACCENT);
    // elsewhere the tool in its colour, group names in cyan
    let y2 = row_of(&buf, "api-tests");
    assert!(cells_of(&buf, y2, "claude").iter().all(|c| c.fg == ORANGE));
    let yg = row_of(&buf, "▾ work");
    assert_eq!(cells_of(&buf, yg, "▾")[0].fg, TEXT);
    let work = cells_of(&buf, yg, "work");
    assert!(
        work.iter()
            .all(|c| c.fg == CYAN && c.modifier.contains(Modifier::BOLD))
    );
    // the header: the name in the accent, the counts in their colours
    assert!(
        cells_of(&buf, 0, "agent-swarm")
            .iter()
            .all(|c| c.fg == ACCENT)
    );
    assert!(cells_of(&buf, 0, "1 running").iter().all(|c| c.fg == GREEN));
    assert!(cells_of(&buf, 0, "1 idle").iter().all(|c| c.fg == TEXT));
    // the chips: "All" active in the accent, the others filled
    assert!(
        cells_of(&buf, 1, " All 5 ")
            .iter()
            .all(|c| (c.fg, c.bg) == (BG, ACCENT) && c.modifier.contains(Modifier::BOLD))
    );
    let run = cells_of(&buf, 1, " ● 1 ");
    assert!(run.iter().all(|c| c.bg == SURFACE), "{run:?}");
    assert_eq!(run[1].fg, GREEN);
    // footer key caps
    let q = cells_of(&buf, buf.area.height - 1, " q ");
    assert!(q.iter().all(|c| (c.fg, c.bg) == (BG, ACCENT)));
    // the preview: the title in the accent, the tool chip purple, the
    // group chip cyan
    let p = a.preview.unwrap();
    let title = preview_cells(&buf, p.header.y, "api");
    assert!(title.iter().all(|c| c.fg == ACCENT));
    let tool = preview_cells(&buf, p.header.y, " claude ");
    assert!(tool.iter().all(|c| (c.fg, c.bg) == (BG, PURPLE)));
    let group = preview_cells(&buf, p.header.y, " work ");
    assert!(group.iter().all(|c| (c.fg, c.bg) == (BG, CYAN)));
    // a status filter: its chip active in the status colour
    key(&mut app, KeyCode::Tab);
    let buf = draw(&app, 120, 35);
    let waiting = cells_of(&buf, 1, " ◉ waiting 1 ");
    assert!(waiting.iter().all(|c| (c.fg, c.bg) == (BG, YELLOW)));
    assert!(cells_of(&buf, 1, " All 5 ").iter().all(|c| c.bg == SURFACE));
    // the keybinding screen: a purple frame on the surface; the keys are
    // no key caps: bold in the selection bar, in the accent elsewhere
    key(&mut app, KeyCode::Esc);
    key(&mut app, KeyCode::Char('?'));
    let buf = draw(&app, 120, 35);
    let r = popup_rect(&buf).unwrap();
    assert_eq!((buf[(r.x, r.y)].fg, buf[(r.x, r.y)].bg), (PURPLE, SURFACE));
    let y = row_of(&buf, "▶ Move down");
    let keys = cells_of(&buf, y, "j ↓ ^n");
    assert!(
        keys.iter().all(|c| (c.fg, c.bg) == (BG, ACCENT)),
        "{keys:?}"
    );
    assert!(
        keys.iter()
            .filter(|c| c.symbol() != " ")
            .all(|c| c.modifier.contains(Modifier::BOLD)),
        "{keys:?}"
    );
    let keys = cells_of(&buf, row_of(&buf, "Move up"), "k ↑ ^p");
    assert!(keys.iter().all(|c| c.bg == SURFACE), "{keys:?}");
    assert!(
        keys.iter()
            .filter(|c| c.symbol() != " ")
            .all(|c| c.fg == ACCENT && c.modifier.contains(Modifier::BOLD)),
        "{keys:?}"
    );
    assert!(
        cells_of(&buf, y, "Move down")
            .iter()
            .all(|c| c.bg == ACCENT)
    );
    // a delete question: a red frame
    key(&mut app, KeyCode::Esc);
    key(&mut app, KeyCode::Char('d'));
    let buf = draw(&app, 120, 35);
    let r = popup_rect(&buf).unwrap();
    assert_eq!(buf[(r.x, r.y)].fg, RED);
}

/// Cells of `needle` in the list (left of the divider; the first row that
/// has it there).
fn list_cells<'b>(buf: &'b Buffer, needle: &str) -> Vec<&'b ratatui::buffer::Cell> {
    for (y, line) in text(buf).iter().enumerate() {
        let list = &line[..line.rfind('│').unwrap_or(line.len())];
        if let Some(start) = list.find(needle) {
            let x0 = width(&line[..start]);
            let y = u16::try_from(y).unwrap();
            return (0..width(needle))
                .map(|i| &buf[(u16::try_from(x0 + i).unwrap(), y)])
                .collect();
        }
    }
    panic!("{needle:?} not in the list:\n{}", screen(buf))
}

/// The cells of `cells` that show a letter or a glyph (not a space, not a
/// cell a wide character covers).
fn inked(cells: Vec<&ratatui::buffer::Cell>) -> Vec<&ratatui::buffer::Cell> {
    let out: Vec<_> = cells
        .into_iter()
        .filter(|c| !c.symbol().trim().is_empty())
        .collect();
    assert!(!out.is_empty());
    out
}

/// The row of the preview that has `needle` right of the divider.
fn preview_row(buf: &Buffer, needle: &str) -> u16 {
    let y = text(buf)
        .iter()
        .position(|l| l.rfind('│').is_some_and(|d| l[d..].contains(needle)))
        .unwrap_or_else(|| panic!("{needle:?} not in the preview:\n{}", screen(buf)));
    u16::try_from(y).unwrap()
}

/// The text roles as agent-deck has them, in both themes: a counted status
/// in its colour (the header, the chips, a group's summary), titles by
/// status, the preview's title, labels, values, notes and hints, the
/// footer's labels. The terminal theme keeps its words in the default
/// colour (coloured words are hard to read on light themes).
#[test]
fn text_roles_follow_agent_deck_in_both_themes() {
    use crate::tui::theme::tokyo_night as tn;
    fn select(app: &mut App, pick: impl Fn(&App, &Row) -> bool) {
        app.selected = app.rows.iter().position(|r| pick(app, r)).unwrap();
        app.update(Msg::Tick, now());
    }
    fn title_is(t: &'static str) -> impl Fn(&App, &Row) -> bool {
        move |a, r| match r {
            Row::Session { index, .. } => a.sessions[*index].title.starts_with(t),
            Row::Group { .. } | Row::Host { .. } => false,
        }
    }
    let none = Modifier::empty();
    let (bold, italic) = (Modifier::BOLD, Modifier::ITALIC);
    for theme in Theme::ALL {
        let deck = theme == Theme::AgentDeck;
        let c = |d: Color, t: Color| if deck { d } else { t };
        let text_c = c(tn::TEXT, Color::Reset);
        let bg = c(tn::BG, Color::Reset);
        // secondary text: agent-deck's dim (lighter, for contrast); faint
        // in the terminal theme
        let (dim, faint) = if deck {
            (tn::TEXT_SECONDARY, none)
        } else {
            (Color::Reset, Modifier::DIM)
        };
        let muted = c(tn::BORDER, Color::DarkGray);
        let (yellow, green, red) = (
            c(tn::YELLOW, Color::Yellow),
            c(tn::GREEN, Color::Green),
            c(tn::RED, Color::Red),
        );
        let mut app = sample_app((140, 35));
        app.settings.theme = theme;
        let name = theme.name();

        // the header and the chips, the selection on a group without
        // badges ("personal"): every session row and "work" unselected
        select(
            &mut app,
            |_, r| matches!(r, Row::Group { name: Some(n), .. } if n == "personal"),
        );
        let buf = draw(&app, 140, 35);
        let is = |cells: Vec<&ratatui::buffer::Cell>, fg: Color, m: Modifier, what: &str| {
            for x in inked(cells) {
                assert_eq!((x.fg, x.modifier), (fg, m), "{name} {what}: {x:?}");
            }
        };
        // glyph and count in one colour, idle in the text colour; the word
        // too in agent-deck (the default colour in the terminal theme)
        for (count, word, cc, wc) in [
            ("◉ 1", " waiting", yellow, c(tn::YELLOW, Color::Reset)),
            ("● 1", " running", green, c(tn::GREEN, Color::Reset)),
            ("○ 1", " idle", text_c, text_c),
            ("✕ 1", " error", red, c(tn::RED, Color::Reset)),
            (
                "■ 1",
                " stopped",
                c(tn::TEXT_SECONDARY, Color::DarkGray),
                dim,
            ),
        ] {
            is(cells_of(&buf, 0, count), cc, none, count);
            is(cells_of(&buf, 0, word), wc, none, word);
            is(cells_of(&buf, 1, count), cc, none, count);
            let fill = c(tn::SURFACE, Color::Reset);
            assert!(cells_of(&buf, 1, count).iter().all(|x| x.bg == fill));
        }
        // the separators are decoration
        is(cells_of(&buf, 0, " · "), muted, none, "separator");

        // list rows: titles in the text colour, bold while working or
        // waiting, underlined after an error; the tool in its colour
        for (title, m) in [
            ("api ", bold),
            ("api-tests", bold),
            ("a really", none),
            ("日本語", Modifier::UNDERLINED),
            ("docs", none),
        ] {
            for x in inked(list_cells(&buf, title)) {
                assert_eq!((x.fg, x.bg, x.modifier), (text_c, bg, m), "{name} {title}");
            }
        }
        is(
            list_cells(&buf, "claude"),
            c(tn::ORANGE, Color::Magenta),
            none,
            "tool",
        );
        // a group: the name bold (cyan in agent-deck), the count in the
        // text colour, its summary in the status colours
        is(
            list_cells(&buf, "work"),
            c(tn::CYAN, Color::Blue),
            bold,
            "group",
        );
        is(list_cells(&buf, "(3)"), text_c, none, "group count");
        is(list_cells(&buf, "◉ 1"), yellow, none, "group summary");
        is(list_cells(&buf, "● 1"), green, none, "group summary");

        // the selected title is bold in the bar, whatever its status
        select(&mut app, title_is("a really"));
        let buf = draw(&app, 140, 35);
        let (bar_fg, bar_bg, bar_m) = if deck {
            (tn::BG, tn::ACCENT, bold)
        } else {
            (Color::Reset, Color::Reset, bold | Modifier::REVERSED)
        };
        for x in inked(list_cells(&buf, "a really")) {
            assert_eq!((x.fg, x.bg, x.modifier), (bar_fg, bar_bg, bar_m), "{name}");
        }
        // the preview's title in the heading style, an idle status after it
        // dim, never bold
        let y = app.areas().preview.unwrap().header.y;
        is(
            preview_cells(&buf, y, "a really"),
            c(tn::ACCENT, Color::Blue),
            bold,
            "preview title",
        );
        is(
            preview_cells(&buf, y, "○"),
            c(tn::DIM, Color::Reset),
            none,
            "badge glyph",
        );
        is(preview_cells(&buf, y, " idle"), dim, faint, "badge word");

        // a running session's preview: labels and values in the text
        // colour, the status in its colour and bold, notes dim, hints
        // slanted, the section heading bold
        select(&mut app, title_is("api"));
        let buf = draw(&app, 140, 35);
        let y = app.areas().preview.unwrap().header.y;
        is(preview_cells(&buf, y, "●"), green, none, "badge glyph");
        is(
            preview_cells(&buf, y, " running"),
            c(tn::GREEN, Color::Reset),
            none,
            "badge word",
        );
        let row = |label: &str| preview_row(&buf, &format!(" {label} "));
        for label in [
            "Status",
            "Path",
            "Group",
            "Tool",
            "Account",
            "Session",
            "Conversation",
            "Activity",
            "Family",
        ] {
            is(preview_cells(&buf, row(label), label), text_c, none, label);
        }
        let ys = row("Status");
        is(preview_cells(&buf, ys, "●"), green, bold, "status glyph");
        is(
            preview_cells(&buf, ys, " running"),
            c(tn::GREEN, Color::Reset),
            bold,
            "status word",
        );
        is(preview_cells(&buf, ys, "1m ago"), dim, faint, "status age");
        is(preview_cells(&buf, ys, " · "), muted, none, "separator");
        is(
            preview_cells(&buf, row("Path"), "~/code/api"),
            text_c,
            none,
            "path",
        );
        is(
            preview_cells(&buf, row("Group"), "work "),
            text_c,
            none,
            "group",
        );
        let yt = row("Tool");
        is(
            preview_cells(&buf, yt, "claude "),
            c(tn::ORANGE, Color::Magenta),
            none,
            "tool",
        );
        is(
            preview_cells(&buf, yt, "claude 200×50"),
            dim,
            faint,
            "pane size",
        );
        is(
            preview_cells(&buf, row("Account"), "work"),
            text_c,
            none,
            "account",
        );
        let yi = row("Session");
        is(preview_cells(&buf, yi, "a1 "), text_c, none, "id");
        is(preview_cells(&buf, yi, "tmux as-a1"), text_c, none, "tmux");
        is(
            preview_cells(&buf, row("Conversation"), "none yet"),
            dim,
            faint | italic,
            "conversation",
        );
        let yo = preview_row(&buf, "Output ");
        is(preview_cells(&buf, yo, "Output"), text_c, bold, "heading");
        is(preview_cells(&buf, yo, "live"), dim, faint, "rule note");
        is(
            preview_cells(&buf, preview_row(&buf, "capturing…"), "capturing…"),
            dim,
            faint | italic,
            "body hint",
        );

        // the footer: labels in the text colour, the app's (keys, quit)
        // dim; the group separators decoration
        let f = buf.area.height - 1;
        is(cells_of(&buf, f, " attach"), text_c, none, "footer label");
        is(cells_of(&buf, f, " keys"), dim, faint, "keys label");
        is(cells_of(&buf, f, " quit"), dim, faint, "quit label");
        is(cells_of(&buf, f, "│"), muted, none, "footer separator");

        // a waiting one without an account: "default" is a stand-in
        select(&mut app, title_is("api-tests"));
        let buf = draw(&app, 140, 35);
        let ya = preview_row(&buf, " Account ");
        is(
            preview_cells(&buf, ya, "default"),
            dim,
            faint | italic,
            "default account",
        );
        // an error: the status bold in red, "(ungrouped)" a stand-in
        select(&mut app, title_is("日本語"));
        let buf = draw(&app, 140, 35);
        let ys = preview_row(&buf, " Status ");
        is(preview_cells(&buf, ys, "✕"), red, bold, "error glyph");
        is(
            preview_cells(&buf, ys, " error"),
            c(tn::RED, Color::Reset),
            bold,
            "error word",
        );
        is(
            preview_cells(&buf, preview_row(&buf, " Group "), "(ungrouped)"),
            dim,
            faint | italic,
            "ungrouped",
        );
        // a stopped one: the status not bold, dim after the title
        select(&mut app, title_is("docs"));
        let buf = draw(&app, 140, 35);
        let ys = preview_row(&buf, " Status ");
        let stopped_glyph = c(tn::DIM, Color::DarkGray);
        is(
            preview_cells(&buf, ys, "■"),
            stopped_glyph,
            none,
            "stopped glyph",
        );
        is(
            preview_cells(&buf, ys, " stopped"),
            dim,
            none,
            "stopped word",
        );
        let y = app.areas().preview.unwrap().header.y;
        is(
            preview_cells(&buf, y, "■"),
            stopped_glyph,
            none,
            "badge glyph",
        );
        is(preview_cells(&buf, y, " stopped"), dim, faint, "badge word");
    }
}

/// Meta text as agent-deck draws it, in both themes: the rows scrolled off
/// the list ("+3 above") dim, a group's member ages dim, stand-ins for what
/// is not there ("No session selected", "No sessions in this group")
/// slanted.
#[test]
fn meta_text_is_dim_and_stand_ins_slanted_in_both_themes() {
    use crate::tui::theme::tokyo_night as tn;
    for theme in Theme::ALL {
        let deck = theme == Theme::AgentDeck;
        let (dim, faint) = if deck {
            (tn::TEXT_SECONDARY, Modifier::empty())
        } else {
            (Color::Reset, Modifier::DIM)
        };
        let name = theme.name();
        let check = |cells: Vec<&ratatui::buffer::Cell>, m: Modifier, what: &str| {
            for x in inked(cells) {
                assert_eq!((x.fg, x.modifier), (dim, faint | m), "{name} {what}");
            }
        };
        // a list longer than the pane, scrolled to its middle
        let sessions: Vec<Session> = (0..30)
            .map(|i| sess(&format!("s{i}"), &format!("s-{i}"), None, Status::Idle))
            .collect();
        let mut app = app_with(sessions, vec![], (120, 20));
        app.settings.theme = theme;
        app.selected = 15;
        app.update(Msg::Tick, now());
        let buf = draw(&app, 120, 20);
        let t = app.areas().titles.unwrap().y;
        let line = &text(&buf)[usize::from(t)];
        for arrow in ['↑', '↓'] {
            let n: String = line[line.find(arrow).unwrap()..]
                .chars()
                .take_while(|c| *c == arrow || c.is_ascii_digit())
                .collect();
            check(cells_of(&buf, t, &n), Modifier::empty(), "scroll");
        }
        // a group's members: the age after the status dim
        let mut app = sample_app((140, 35));
        app.settings.theme = theme;
        key(&mut app, KeyCode::Down); // the work header
        let buf = draw(&app, 140, 35);
        let y = preview_row(&buf, "api-tests");
        let line = &text(&buf)[usize::from(y)];
        let age = line.split_whitespace().last().unwrap();
        assert!(line.contains(&format!("waiting · {age}")), "{line}");
        check(preview_cells(&buf, y, age), Modifier::empty(), "member age");
        // nothing to show: slanted
        for (groups, says) in [
            (vec![], "No session selected."),
            (vec![group("g")], "No sessions in this group."),
        ] {
            let mut empty = app_with(vec![], groups, (140, 35));
            empty.settings.theme = theme;
            let buf = draw(&empty, 140, 35);
            let y = preview_row(&buf, says);
            check(preview_cells(&buf, y, says), Modifier::ITALIC, says);
        }
    }
}

/// Cells of `needle` in the preview's part of row `y` (right of the divider).
fn preview_cells<'b>(buf: &'b Buffer, y: u16, needle: &str) -> Vec<&'b ratatui::buffer::Cell> {
    let line = &text(buf)[usize::from(y)];
    let div = line.rfind('│').unwrap() + '│'.len_utf8();
    let start = div
        + line[div..]
            .find(needle)
            .unwrap_or_else(|| panic!("{needle:?} not in {line:?}"));
    let x0 = width(&line[..start]);
    (0..width(needle))
        .map(|i| &buf[(u16::try_from(x0 + i).unwrap(), y)])
        .collect()
}

/// The captured pane keeps its own colours; its default colours are the
/// theme's text and background (readable whatever the terminal's are).
#[test]
fn agent_deck_previews_keep_the_panes_colours() {
    use crate::tui::theme::tokyo_night::{BG, TEXT};
    let mut app = deck(sample_app((120, 35)));
    key(&mut app, KeyCode::Down);
    key(&mut app, KeyCode::Down); // api
    capture(
        &mut app,
        "a1",
        "\u{1b}[32mgreen\u{1b}[0m plain \u{1b}[38;2;1;2;3mrgb\u{1b}[0m \u{1b}[41mredbg\u{1b}[0m \
         \u{1b}[7mrev\u{1b}[0m \u{1b}[1;35mbold\u{1b}[0m \u{1b}[38;5;208mx256\u{1b}[0m",
    );
    let buf = draw(&app, 120, 35);
    let y = row_of(&buf, "green plain rgb");
    let cell = |needle: &str| preview_cells(&buf, y, needle)[0].clone();
    // (as the capture's escapes give them)
    let parsed = |sgr: &str| {
        crate::tui::ansi::parse(&format!("\u{1b}[{sgr}mx"))[0].spans[0]
            .style
            .fg
            .unwrap()
    };
    assert_eq!((cell("green").fg, cell("green").bg), (Color::Green, BG));
    assert_eq!((cell("plain").fg, cell("plain").bg), (TEXT, BG));
    assert_eq!(cell("rgb").fg, parsed("38;2;1;2;3"));
    assert_eq!(cell("redbg").bg, Color::Red);
    let rev = cell("rev");
    assert!(rev.modifier.contains(Modifier::REVERSED));
    assert_eq!((rev.fg, rev.bg), (TEXT, BG));
    let bold = cell("bold");
    assert_eq!(bold.fg, Color::Magenta);
    assert!(bold.modifier.contains(Modifier::BOLD));
    assert_eq!(cell("x256").fg, parsed("38;5;208"));
    // the rest of the pane: the theme's background
    let body = app.areas().preview.unwrap().body;
    for x in body.x..body.x + body.width {
        assert_eq!(buf[(x, body.y + body.height - 1)].bg, BG);
    }
}

/// The themes only change how things look, never what is on screen; and
/// `NO_COLOR` draws exactly as the terminal theme does without colours.
#[test]
fn themes_change_only_the_colours_and_no_color_wins() {
    let terminal = deck_states().into_iter().map(|(_, mut a)| {
        a.settings.theme = Theme::Terminal;
        a
    });
    for ((name, mut a), mut t) in deck_states().into_iter().zip(terminal) {
        for (w, h) in [(120u16, 35u16), (60, 20)] {
            a.update(Msg::Resize(w, h), now());
            t.update(Msg::Resize(w, h), now());
            a.settings.no_color = false;
            t.settings.no_color = false;
            assert_eq!(screen(&draw(&a, w, h)), screen(&draw(&t, w, h)), "{name}");
            a.settings.no_color = true;
            t.settings.no_color = true;
            let plain = draw(&a, w, h);
            assert_eq!(plain, draw(&t, w, h), "{name} {w}x{h}");
            assert!(
                plain
                    .content
                    .iter()
                    .all(|c| c.fg == Color::Reset && c.bg == Color::Reset)
            );
            // the selection (or behind a popup, the dimmed backdrop)
            let shows = if matches!(a.mode, Mode::Keys(_) | Mode::Dialog(_)) {
                Modifier::DIM
            } else {
                Modifier::REVERSED
            };
            assert!(plain.content.iter().any(|c| c.modifier.contains(shows)));
        }
    }
}

/// Draw-time benchmark, not a correctness test. Run with
/// `cargo test --release --lib draw_benchmark -- --ignored --nocapture`.
/// A 40-session list in 5 groups at 170x45 with a coloured 60-line preview;
/// the selection alternates so every frame has a non-empty diff.
#[test]
#[ignore]
fn draw_benchmark() {
    let names = ["abbey", "archives", "data_store", "home", "mesh"];
    let statuses = [
        Status::Running,
        Status::Waiting,
        Status::Idle,
        Status::Stopped,
        Status::Error,
        Status::Stopped,
        Status::Idle,
    ];
    let mut sessions = Vec::new();
    for i in 0..40usize {
        let mut s = sess(
            &format!("s{i:02}"),
            &format!("session {i} 日本語 with a longer title"),
            Some(names[i % names.len()]),
            statuses[i % statuses.len()],
        );
        s.status_updated_at = WALL0 - 90_000 * i64::try_from(i).unwrap();
        if i % 9 == 4 {
            s.parent_id = Some("s00".into());
        }
        sessions.push(s);
    }
    let groups: Vec<Group> = names.iter().map(|n| group(n)).collect();
    let mut app = app_with(sessions, groups, (170, 45));
    let text: String = (0..60)
        .map(|i| {
            format!(
                "\u{1b}[3{}mline {i} of output\u{1b}[0m and plain text\n",
                i % 8
            )
        })
        .collect();
    app.update(
        Msg::Preview(Box::new(PreviewUpdate {
            id: "s00".into(),
            result: Ok(crate::tui::ansi::parse(&text)),
            activity: 0,
            captured_at_ms: WALL0,
            lines: 60,
            recorded: false,
        })),
        now(),
    );
    let first = app
        .rows
        .iter()
        .position(|r| matches!(r, Row::Session { .. }))
        .unwrap();
    let mut t = Terminal::new(TestBackend::new(170, 45)).unwrap();
    let n = 3000u32;
    let mut total = Duration::ZERO;
    for i in 0..n {
        app.selected = first + usize::try_from(i % 2).unwrap();
        let start = Instant::now();
        t.draw(|f| render(&app, f)).unwrap();
        total += start.elapsed();
    }
    println!(
        "draw_benchmark: {:.1} us per frame over {n} frames",
        total.as_secs_f64() * 1e6 / f64::from(n)
    );
    // The same frame again and again: the render itself, no diff to flush.
    app.selected = first;
    let mut total = Duration::ZERO;
    for _ in 0..n {
        let start = Instant::now();
        t.draw(|f| render(&app, f)).unwrap();
        total += start.elapsed();
    }
    println!(
        "draw_benchmark (unchanged frame): {:.1} us per frame",
        total.as_secs_f64() * 1e6 / f64::from(n)
    );
}

// ----- popups ------------------------------------------------------------------

/// The content area of the popup frame `r` (inside the border and the
/// padding).
fn popup_content(r: Rect, vpad: bool) -> Rect {
    let hp = hpad(r.width);
    let vp = u16::from(vpad);
    Rect {
        x: r.x + 1 + hp,
        y: r.y + 1 + vp,
        width: r.width - 2 - 2 * hp,
        height: r.height - 2 - 2 * vp,
    }
}

/// While a popup is open everything behind it is drawn in the backdrop
/// style only (no colours of its own, no bold); closing the popup brings
/// the screen back exactly.
#[test]
fn popups_dim_what_is_behind_them_and_closing_restores_it() {
    let opens: [(&str, &[KeyCode]); 6] = [
        ("keys", &[KeyCode::Char('?')]),
        ("new", &[KeyCode::Char('n')]),
        ("child", &[KeyCode::Char('c')]),
        ("delete", &[KeyCode::Char('d')]),
        ("rename", &[KeyCode::Char('R')]),
        ("move", &[KeyCode::Char('m')]),
    ];
    for theme in Theme::ALL {
        for (w, h) in [(120u16, 35u16), (80, 24), (40, 12)] {
            for (name, keys) in opens {
                let mut app = sample_app((w, h));
                app.settings.theme = theme;
                capture(
                    &mut app,
                    "a4",
                    "\u{1b}[1;31mred\u{1b}[0m \u{1b}[7mrev\u{1b}[0m",
                );
                let before = draw(&app, w, h);
                for k in keys {
                    key(&mut app, *k);
                }
                let buf = draw(&app, w, h);
                let at = format!("{name} ({}) {w}x{h}:\n{}", theme.name(), screen(&buf));
                let r = popup_rect(&buf).unwrap_or_else(|| panic!("no popup: {at}"));
                let _palette = theme::apply(theme);
                let b = theme::backdrop();
                let mut behind = 0;
                for y in 0..h {
                    let mut skip = 0;
                    for x in 0..w {
                        // (the backend never gets the cell a wide
                        // character covers)
                        if skip > 0 {
                            skip -= 1;
                            continue;
                        }
                        skip = width(buf[(x, y)].symbol()).saturating_sub(1);
                        if r.contains(Position::new(x, y)) {
                            continue;
                        }
                        let c = &buf[(x, y)];
                        assert_eq!(
                            (c.fg, c.bg, c.modifier),
                            (
                                b.fg.unwrap_or(Color::Reset),
                                b.bg.unwrap_or(Color::Reset),
                                b.add_modifier
                            ),
                            "{x},{y}: {at}"
                        );
                        behind += 1;
                    }
                }
                assert!(behind > 0, "{at}");
                // the popup itself is in full colour
                let inside = &buf[(r.x + 1, r.y + 1)];
                assert!(!inside.modifier.contains(Modifier::DIM), "{at}");
                assert_ne!(
                    (buf[(r.x, r.y)].fg, buf[(r.x, r.y)].bg),
                    (b.fg.unwrap_or(Color::Reset), b.bg.unwrap_or(Color::Reset)),
                    "{at}"
                );
                drop(_palette);
                key(&mut app, KeyCode::Esc);
                assert_eq!(app.mode, Mode::Normal, "{name}");
                assert_eq!(draw(&app, w, h), before, "{at}");
            }
        }
    }
}

/// The new-session dialog: fields filled across their width, the focused
/// one marked (accent bar, label, its own fill) and only that one, the
/// name first; Tab moves the mark down the fields in order.
#[test]
fn dialog_fields_are_filled_and_one_is_focused() {
    let labels = ["Name", "Path", "Group", "Tool", "Account", "Start"];
    for theme in Theme::ALL {
        for (w, h) in [(120u16, 35u16), (80, 24), (40, 12)] {
            let mut app = sample_app((w, h));
            app.settings.theme = theme;
            key(&mut app, KeyCode::Char('n'));
            for step in 0..labels.len() {
                let buf = draw(&app, w, h);
                let at = format!("{} {w}x{h} step {step}:\n{}", theme.name(), screen(&buf));
                let r = popup_rect(&buf).unwrap_or_else(|| panic!("{at}"));
                let rows = text(&buf);
                // the field rows, in order
                let ys: Vec<u16> = labels
                    .iter()
                    .map(|l| {
                        (r.y + 1..r.y + r.height - 1)
                            .find(|y| {
                                let line: String = rows[usize::from(*y)].chars().collect();
                                line.contains(&format!(" {l} "))
                            })
                            .unwrap_or_else(|| panic!("{l} missing: {at}"))
                    })
                    .collect();
                assert!(ys.windows(2).all(|p| p[0] < p[1]), "in order: {at}");
                let c = popup_content(r, h >= 35 || (h >= 24 && w >= 40));
                let _palette = theme::apply(theme);
                let marked: Vec<usize> = ys
                    .iter()
                    .enumerate()
                    .filter(|(_, y)| buf[(c.x, **y)].symbol() == "▌")
                    .map(|(i, _)| i)
                    .collect();
                assert_eq!(marked, [step], "exactly one focused field: {at}");
                for (i, y) in ys.iter().enumerate() {
                    let focused = i == step;
                    let label = &buf[(c.x + 2, *y)];
                    let ls = theme::field_label(focused);
                    assert_eq!(label.fg, ls.fg.unwrap_or(Color::Reset), "{i}: {at}");
                    assert!(label.modifier.contains(ls.add_modifier), "{i}: {at}");
                    // the field: from after the label to the content's edge
                    let fill = theme::input(focused);
                    let x0 = c.x + u16::try_from(FIELD_HEAD_W).unwrap();
                    assert!(x0 < c.x + c.width, "{at}");
                    let mut skip = 0;
                    for x in x0..c.x + c.width {
                        let cell = &buf[(x, *y)];
                        // (the backend never gets the cell a wide
                        // character covers)
                        if skip > 0 {
                            skip -= 1;
                            continue;
                        }
                        skip = width(cell.symbol()).saturating_sub(1);
                        match fill.bg {
                            Some(bg) => assert_eq!(cell.bg, bg, "{i} at {x}: {at}"),
                            None => assert!(
                                cell.modifier.contains(fill.add_modifier),
                                "{i} at {x}: {at}"
                            ),
                        }
                    }
                }
                // the focused and the other fields look different
                assert_ne!(theme::input(true), theme::input(false));
                assert_ne!(theme::field_label(true), theme::field_label(false));
                // the empty name shows its placeholder, not as typed text
                if step == 0 {
                    let y = ys[0];
                    assert!(
                        rows[usize::from(y)].contains("optional: defaults to the directory name")
                            || w < 80,
                        "{at}"
                    );
                    let x = c.x + u16::try_from(FIELD_HEAD_W).unwrap() + 1;
                    let ph = theme::input(true).patch(theme::placeholder());
                    assert!(buf[(x, y)].modifier.contains(ph.add_modifier), "{at}");
                    assert_eq!(buf[(x, y)].fg, ph.fg.unwrap_or(Color::Reset), "{at}");
                }
                drop(_palette);
                key(&mut app, KeyCode::Tab);
            }
        }
    }
    // typed text replaces the placeholder
    let mut app = sample_app((120, 35));
    key(&mut app, KeyCode::Char('n'));
    for ch in "my name".chars() {
        key(&mut app, KeyCode::Char(ch));
    }
    let s = screen(&draw(&app, 120, 35));
    assert!(s.contains("▌ Name      my name"), "{s}");
    assert!(!s.contains("optional: defaults"), "{s}");
}

/// The keybinding screen: the selected action is a selection bar across
/// the popup like the list's, its keys in it as plain text; the actions'
/// keys are no key caps (only the hint line has them); waiting for a key
/// and asking a question fill the prompt line; the section headings are
/// filled.
#[test]
fn the_keys_screen_has_a_selection_bar_and_a_filled_prompt() {
    for theme in Theme::ALL {
        for (w, h) in [(120u16, 35u16), (80, 24), (40, 12)] {
            let mut app = sample_app((w, h));
            app.settings.theme = theme;
            key(&mut app, KeyCode::Char('?'));
            key(&mut app, KeyCode::Down);
            key(&mut app, KeyCode::Down);
            let buf = draw(&app, w, h);
            let at = format!("{} {w}x{h}:\n{}", theme.name(), screen(&buf));
            let r = popup_rect(&buf).unwrap_or_else(|| panic!("{at}"));
            let c = popup_content(r, false);
            let _palette = theme::apply(theme);
            let bar = theme::in_bar(theme::text());
            let y = (c.y..c.y + c.height)
                .find(|y| buf[(c.x, *y)].symbol() == "▶")
                .unwrap_or_else(|| panic!("no selected row: {at}"));
            assert!(text(&buf)[usize::from(y)].contains("Go to the t"), "{at}");
            // the whole row in the bar, its keys ("g", "Home") bold in it
            for x in c.x + 1..c.x + c.width {
                let cell = &buf[(x, y)];
                assert_eq!(cell.fg, bar.fg.unwrap_or(Color::Reset), "{x}: {at}");
                assert_eq!(cell.bg, bar.bg.unwrap_or(Color::Reset), "{x}: {at}");
                assert!(cell.modifier.contains(bar.add_modifier), "{x}: {at}");
            }
            let line = &text(&buf)[usize::from(y)];
            let g = u16::try_from(width(&line[..line.find(" g ").unwrap()]) + 1).unwrap();
            assert!(buf[(g, y)].modifier.contains(Modifier::BOLD), "{at}");
            // the keys are no key caps: none above the hint line (the
            // selection bar is left out, checked above: agent-deck's bar
            // with bold text in it looks like a key cap)
            let hints_y = (c.y..c.y + c.height)
                .rev()
                .find(|yy| (c.x..c.x + c.width).any(|x| is_cap(&app, &buf[(x, *yy)])))
                .unwrap_or_else(|| panic!("no hint chips: {at}"));
            assert!(text(&buf)[usize::from(hints_y)].contains("move"), "{at}");
            for yy in (c.y..hints_y).filter(|yy| *yy != y) {
                for x in c.x..c.x + c.width {
                    assert!(!is_cap(&app, &buf[(x, yy)]), "a key cap at {x},{yy}: {at}");
                }
            }
            // the headings are filled chips (scrolled away when short)
            let heading = (c.y..c.y + c.height)
                .find(|y| text(&buf)[usize::from(*y)].contains(" NAVIGATION "));
            assert!(heading.is_some() || h < 35, "{at}");
            if let Some(hy) = heading {
                let hs = theme::popup_heading();
                let mx = (c.x..c.x + c.width)
                    .find(|x| buf[(*x, hy)].symbol() == "N")
                    .unwrap();
                assert_eq!(buf[(mx, hy)].fg, hs.fg.unwrap_or(Color::Reset), "{at}");
                assert_eq!(buf[(mx, hy)].bg, hs.bg.unwrap_or(Color::Reset), "{at}");
                assert!(buf[(mx, hy)].modifier.contains(hs.add_modifier), "{at}");
            }
            drop(_palette);
            // waiting for a key, then a question: the prompt line filled
            for (keys, warn, words) in [
                (vec![KeyCode::Enter], false, "Press the new key"),
                (vec![KeyCode::Char('j')], true, "is bound to"),
            ] {
                for k in keys {
                    key(&mut app, k);
                }
                let buf = draw(&app, w, h);
                let at = format!("{} {w}x{h}:\n{}", theme.name(), screen(&buf));
                let r = popup_rect(&buf).unwrap();
                let c = popup_content(r, false);
                let _palette = theme::apply(theme);
                let p = theme::prompt(warn);
                let Some(y) =
                    (c.y..c.y + c.height).find(|y| text(&buf)[usize::from(*y)].contains(words))
                else {
                    // (the line is cut where the popup is narrow)
                    assert!(w < 80, "{words}: {at}");
                    continue;
                };
                for x in c.x..c.x + c.width {
                    let cell = &buf[(x, y)];
                    assert_eq!(cell.bg, p.bg.unwrap_or(Color::Reset), "{x}: {at}");
                    assert!(cell.modifier.contains(p.add_modifier), "{x}: {at}");
                }
            }
        }
    }
}

// ----- agent-deck's glyphs: the marker, the logo, starting ------------------

/// The column where `needle` starts on row `y`.
fn col_of(buf: &Buffer, y: u16, needle: &str) -> u16 {
    let line = &text(buf)[usize::from(y)];
    let start = line
        .find(needle)
        .unwrap_or_else(|| panic!("{needle:?} not in {line:?}"));
    u16::try_from(width(&line[..start])).unwrap()
}

/// The rows of `r` that show the selection marker.
fn marked_rows(buf: &Buffer, r: Rect) -> Vec<u16> {
    (r.y..r.y + r.height)
        .filter(|y| (r.x..r.x + r.width).any(|x| buf[(x, *y)].symbol() == theme::MARKER))
        .collect()
}

/// The session list has no marker: whichever group or session row is
/// selected, no `▶` anywhere and every row's gutter blank. On the
/// keybinding screen `▶`, in the marker's style, sits in the gutter of the
/// selected action and nowhere else.
#[test]
fn the_marker_is_only_on_the_keybinding_screen() {
    for t in Theme::ALL {
        let mut app = sample_app((120, 30));
        app.settings.theme = t;
        for _ in 0..app.rows.len() {
            let buf = draw(&app, 120, 30);
            let a = app.areas();
            let at = format!("{} row {}:\n{}", t.name(), app.selected, screen(&buf));
            assert_eq!(marked_rows(&buf, buf.area), Vec::<u16>::new(), "{at}");
            for row in a.list_inner.y..a.list_inner.y + a.list_inner.height {
                assert_eq!(buf[(a.list_inner.x, row)].symbol(), " ", "{row}: {at}");
            }
            key(&mut app, KeyCode::Down);
        }
        // the keybinding screen: the selected action only
        key(&mut app, KeyCode::Char('?'));
        for _ in 0..4 {
            let buf = draw(&app, 120, 30);
            let at = format!("{}:\n{}", t.name(), screen(&buf));
            let r = popup_rect(&buf).unwrap_or_else(|| panic!("{at}"));
            let c = popup_content(r, false);
            let rows = marked_rows(&buf, c);
            assert_eq!(rows.len(), 1, "{at}");
            let marker = &buf[(c.x, rows[0])];
            assert_eq!(marker.symbol(), "▶", "{at}");
            let _palette = theme::apply(t);
            let style = theme::marker();
            assert_eq!(marker.fg, style.fg.unwrap_or(Color::Reset), "{at}");
            assert!(marker.modifier.contains(style.add_modifier), "{at}");
            drop(_palette);
            let Mode::Keys(v) = &app.mode else {
                panic!("the keybinding screen closed")
            };
            let label = v.cmd().label();
            assert!(
                text(&buf)[usize::from(rows[0])].contains(&format!("▶ {label}")),
                "{label}: {at}"
            );
            key(&mut app, KeyCode::Down);
        }
    }
}

/// The header starts with agent-deck's logo, "● ● ○" right before the
/// name: its dots a cell apart (a glyph a font draws wider than its cell
/// does not run into the next dot) and always lit, a fixed brand mark in
/// green, orange (yellow in the terminal theme) and grey, whatever the
/// sessions' statuses (none of them, before the first status pass, or
/// all), in both themes; a waiting session's count keeps its yellow `◉`.
#[test]
fn the_header_logo_is_a_fixed_mark_its_dots_a_cell_apart() {
    use crate::tui::theme::tokyo_night::{BG, DIM, GREEN, ORANGE, YELLOW};
    let mixes: [&[Status]; 8] = [
        &[],
        &[Status::Running],
        &[Status::Waiting],
        &[Status::Idle],
        &[Status::Running, Status::Idle, Status::Idle],
        &[Status::Waiting, Status::Stopped],
        // none of the logo's statuses: still lit
        &[Status::Starting, Status::Stopped, Status::Error],
        &[
            Status::Running,
            Status::Waiting,
            Status::Idle,
            Status::Error,
        ],
    ];
    for t in Theme::ALL {
        let (dots, bg, yellow) = match t {
            Theme::AgentDeck => ([GREEN, ORANGE, DIM], BG, YELLOW),
            Theme::Terminal => (
                [Color::Green, Color::Yellow, Color::Reset],
                Color::Reset,
                Color::Yellow,
            ),
        };
        let check = |app: &App, present: &[Status]| {
            let buf = draw(app, 120, 30);
            let top = &text(&buf)[0];
            let at = format!("{} {present:?}: {top}", t.name());
            assert!(top.starts_with(" ● ● ○ agent-swarm  "), "{at}");
            for (i, (dot, _)) in theme::LOGO.iter().enumerate() {
                let x = 1 + 2 * u16::try_from(i).unwrap();
                let c = &buf[(x, 0)];
                assert_eq!(c.symbol(), *dot, "{at}");
                assert_eq!(c.fg, dots[i], "dot {i}: {at}");
                assert_eq!(c.bg, bg, "dot {i}: {at}");
                assert!(
                    !c.modifier
                        .intersects(Modifier::REVERSED | Modifier::DIM | Modifier::BOLD),
                    "{at}"
                );
                // a blank cell after each dot, on the frame's background
                let gap = &buf[(x + 1, 0)];
                assert_eq!(gap.symbol(), " ", "dot {i}: {at}");
                assert_eq!(gap.bg, bg, "dot {i}: {at}");
            }
            // the name right after it, a cell from the last dot
            assert_eq!(col_of(&buf, 0, "agent-swarm"), 7, "{at}");
            // the waiting status is not the logo's: its own glyph, yellow
            if present.contains(&Status::Waiting) {
                let waiting = cells_of(&buf, 0, "◉ 1 waiting");
                assert_eq!(waiting[0].symbol(), "◉", "{at}");
                assert_eq!(waiting[0].fg, yellow, "{at}");
            }
        };
        let mut loading = App::new(settings(), (120, 30), now());
        loading.settings.theme = t;
        check(&loading, &[]);
        for mix in mixes {
            let sessions = mix
                .iter()
                .enumerate()
                .map(|(i, st)| sess(&format!("s{i}"), &format!("t{i}"), None, *st))
                .collect();
            let mut app = app_with(sessions, vec![], (120, 30));
            app.settings.theme = t;
            check(&app, mix);
        }
    }
}

/// The logo is the first part of the header to go: it shows only with
/// everything else (the status words, pass time, version, health); just
/// below that width the rest is still whole. No width panics.
#[test]
fn a_narrow_header_drops_the_logo_first() {
    let version = concat!("v", env!("CARGO_PKG_VERSION"));
    let parts = [
        "◉ 1 waiting",
        "● 1 running",
        "○ 1 idle",
        "✕ 1 error",
        "■ 1 stopped",
        "pass 2.3ms",
        "tmux ✓",
        version,
    ];
    for t in Theme::ALL {
        // a chips line and none (the header shows the active filter)
        for (h, keys) in [(30u16, vec![]), (12, vec![KeyCode::Tab])] {
            let mut app = sample_app((120, h));
            app.settings.theme = t;
            for k in keys {
                key(&mut app, k);
            }
            let mut first: Option<u16> = None;
            let mut prev = String::new();
            for w in 0..=160u16 {
                app.update(Msg::Resize(w, h), now());
                let buf = draw(&app, w, h);
                let top = text(&buf).into_iter().next().unwrap_or_default();
                let at = format!("{} {w}x{h}: {top:?}", t.name());
                let logo = top.starts_with(" ● ● ○ agent-swarm");
                match first {
                    None if logo => {
                        first = Some(w);
                        // one cell less: everything but the logo
                        assert!(prev.starts_with(" agent-swarm"), "{at}\n{prev:?}");
                        for p in parts {
                            assert!(prev.contains(p), "{p}: {prev:?}");
                        }
                    }
                    None => assert!(!top.contains("● ● ○"), "{at}"),
                    Some(_) => assert!(logo, "the logo came and went: {at}"),
                }
                if logo {
                    for p in parts {
                        assert!(top.contains(p), "{p}: {at}");
                    }
                }
                prev = top;
            }
            let first = first.unwrap_or_else(|| panic!("{} {h}: no logo", t.name()));
            assert!(
                (100..=130).contains(&first),
                "{} {h}: from {first}",
                t.name()
            );
        }
    }
}

/// Every status glyph in the chrome has a blank cell after it before any
/// text: the logo's dots, the header's counts (full and compact), the
/// filter chips (and the active filter in the header), a group's summary
/// in the list and the preview, the list rows, the preview's title, fields
/// and members; a cut takes the glyph with it rather than leave "◉…".
/// A glyph drawn from a fallback font can be wider than its cell; with no
/// gap it runs into what follows. Every status, in both themes, with each row selected and a
/// group collapsed; the header and chips line (and the header alone,
/// showing the active filter) at every width from 20 columns. (No pane is
/// captured: the whole screen is chrome.)
#[test]
fn every_status_glyph_in_the_chrome_has_a_blank_cell_after_it() {
    let glyphs: Vec<&str> = Status::ALL.iter().map(|s| glyph(*s)).collect();
    let (mut s, g) = sample_sessions();
    s.push(sess("a6", "booting", Some("work"), Status::Starting));
    let check = |app: &App, w: u16, h: u16, what: &str| -> usize {
        let buf = draw(app, w, h);
        let mut seen = 0;
        for y in 0..h {
            for x in 0..w {
                let sym = buf[(x, y)].symbol();
                if !glyphs.contains(&sym) {
                    continue;
                }
                seen += 1;
                // (the last cell of a row has nothing after it)
                if x + 1 < w {
                    let next = buf[(x + 1, y)].symbol();
                    assert_eq!(
                        next,
                        " ",
                        "{sym} at {x},{y} ({what}, {w}x{h}):\n{}",
                        screen(&buf)
                    );
                }
            }
        }
        seen
    };
    for t in Theme::ALL {
        let app_at = |w: u16, h: u16| {
            let mut app = app_with(s.clone(), g.clone(), (w, h));
            app.settings.theme = t;
            app
        };
        // each row selected (the preview's title, fields or members), a
        // group collapsed (its summary on the row and in the preview)
        for w in [200u16, 160, 140, 120, 100, 90, 80, 72, 60, 40] {
            let mut app = app_at(w, 35);
            let at = |app: &App| format!("{}, row {}", t.name(), app.selected);
            for _ in 0..app.rows.len() {
                check(&app, w, 35, &at(&app));
                key(&mut app, KeyCode::Down);
            }
            app.selected = app
                .rows
                .iter()
                .position(|r| matches!(r, Row::Group { name: Some(n), .. } if n == "work"))
                .unwrap();
            app.update(Msg::Tick, now());
            key(&mut app, KeyCode::Char(' '));
            check(&app, w, 35, &format!("{}, collapsed", t.name()));
        }
        // the header and the chips line where they are cut: the logo and
        // the counts (full or compact), the chips, the active filter
        for h in [35u16, 12] {
            for w in 20..=140u16 {
                let mut app = app_at(w, h);
                let seen = check(&app, w, h, t.name());
                assert!(seen > 0, "{} {w}x{h}", t.name());
                key(&mut app, KeyCode::Tab);
                check(&app, w, h, &format!("{}, filtered", t.name()));
            }
        }
    }
}

/// A cut never leaves a status glyph against the `…`: the glyph goes too,
/// whether it ends the span that is cut or the one before; other cuts are
/// as they were.
#[test]
fn a_cut_takes_a_status_glyph_with_it() {
    let clip = |parts: &[&str], max: usize| -> (String, usize) {
        let mut s = Spans::default();
        for p in parts {
            s.push((*p).to_string(), Style::new());
        }
        let c = s.clip(max);
        let text: String = c.spans.iter().map(|x| x.content.as_ref()).collect();
        assert_eq!(width(&text), c.width, "{text:?}");
        (text, c.width)
    };
    let is = |text: &str, w: usize| (text.to_string(), w);
    // in the span that is cut: "◉ 1" in two cells
    assert_eq!(clip(&["x ", "◉ 1"], 4), is("x …", 3));
    // ending the span before: "■", then " 1 " cut to one cell
    assert_eq!(clip(&[" ", "■", " 1 "], 3), is(" …", 2));
    assert_eq!(clip(&["a ●", " running"], 4), is("a …", 3));
    // otherwise as before: the glyph keeps its gap, the rest is cut
    assert_eq!(clip(&["◉ 1 waiting"], 5), is("◉ 1 …", 5));
    assert_eq!(clip(&["◉", " waiting"], 4), is("◉ w…", 4));
    assert_eq!(clip(&["abc", "def"], 4), is("abc…", 4));
    // a glyph in the last cell (nothing after it to cut) stays
    assert_eq!(clip(&["◉", " 1"], 1), is("◉", 1));
}

/// `⟳` takes one cell like every other glyph: with a starting session
/// selected, the list's columns (glyph, title, tool, divider) and the
/// preview's (field values, the chips at the right edge) line up.
#[test]
fn the_starting_glyph_keeps_the_columns_aligned() {
    let s = vec![
        sess("b1", "booting", Some("g"), Status::Starting),
        sess("r1", "running", Some("g"), Status::Running),
        sess("i1", "resting", Some("g"), Status::Idle),
    ];
    for t in Theme::ALL {
        let mut app = app_with(s.clone(), vec![group("g")], (120, 30));
        app.settings.theme = t;
        while app.selected_session().is_none_or(|x| x.title != "booting") {
            key(&mut app, KeyCode::Down);
        }
        let buf = draw(&app, 120, 30);
        let at = format!("{}:\n{}", t.name(), screen(&buf));
        let a = app.areas();
        let rows = [
            (row_of(&buf, "⟳ booting"), "⟳"),
            (row_of(&buf, "● running"), "●"),
            (row_of(&buf, "○ resting"), "○"),
        ];
        assert_eq!(buf[(0, rows[0].0)].symbol(), " ", "{at}");
        assert_eq!(buf[(0, rows[1].0)].symbol(), " ", "{at}");
        let glyph_x = col_of(&buf, rows[0].0, "⟳");
        let tool_x = col_of(&buf, rows[0].0, "claude");
        let d = a.divider.unwrap().x;
        for (y, g) in rows {
            assert_eq!(col_of(&buf, y, g), glyph_x, "{g}: {at}");
            assert_eq!(buf[(glyph_x + 1, y)].symbol(), " ", "{g}: {at}");
            assert_ne!(buf[(glyph_x + 2, y)].symbol(), " ", "{g}: {at}");
            assert_eq!(col_of(&buf, y, "claude"), tool_x, "{g}: {at}");
            assert_eq!(buf[(d, y)].symbol(), "│", "{g}: {at}");
        }
        // the bar runs from the title to the list's edge
        let _palette = theme::apply(t);
        let bar = theme::in_bar(theme::text());
        for x in glyph_x + 2..a.list.width {
            let c = &buf[(x, rows[0].0)];
            assert_eq!(c.bg, bar.bg.unwrap_or(Color::Reset), "{x}: {at}");
            assert!(c.modifier.contains(bar.add_modifier), "{x}: {at}");
        }
        drop(_palette);
        // the preview: its title with the status, chips flush right; the
        // field values in one column
        let p = a.preview.unwrap().header;
        let title = &text(&buf)[usize::from(p.y)];
        assert!(title.contains("booting  ⟳ starting"), "{at}");
        let right = p.x + p.width - 1;
        assert_eq!(buf[(right - 1, p.y)].symbol(), "g", "{at}");
        let status = row_of(&buf, "Status        ⟳ starting");
        let path = row_of(&buf, "/work/booting");
        assert_eq!(
            col_of(&buf, status, "⟳ starting"),
            col_of(&buf, path, "/work/booting"),
            "{at}"
        );
        // the header and chips count it
        let lines = text(&buf);
        assert!(lines[0].contains("⟳ 1 starting"), "{at}");
        assert!(lines[1].contains(" ⟳ 1 "), "{at}");
    }
}

#[test]
fn the_notification_screen_shows_every_setting_and_fits_any_size() {
    let mut app = sample_app((80, 24));
    key(&mut app, KeyCode::Char('N'));
    assert!(matches!(app.mode, Mode::Notify(_)));
    let s = screen(&draw(&app, 80, 24));
    for want in [
        "Notifications",
        "SOUND",
        "POPUP",
        "NOTIFY FOR",
        "Sound when done",
        "◂ none ▸",
        "Sound for input / errors",
        "same as done",
        "Volume",
        "100%",
        "Desktop popup",
        "Popup closes after",
        "5 s",
        "Attached session too",
        "Played when a session finishes its turn.",
        "change",
        "test",
    ] {
        assert!(s.contains(want), "{want:?} missing:\n{s}");
    }
    // a sound picked: shown on its row and in the status line
    key(&mut app, KeyCode::Right);
    let s = screen(&draw(&app, 80, 24));
    assert!(s.contains("◂ bell ▸"), "{s}");
    assert!(s.contains("Sound when done: bell"), "{s}");
    // the selection moves with the arrow
    key(&mut app, KeyCode::Down);
    let s = screen(&draw(&app, 80, 24));
    assert!(s.contains("◂ same as done ▸"), "{s}");
    // any size: never panics, rows never wider than the popup
    for w in [1u16, 2, 5, 12, 20, 33, 40, 59, 60, 61, 79, 80, 81, 120] {
        for h in [1u16, 2, 3, 4, 5, 6, 8, 11, 12, 13, 16, 20, 35] {
            app.update(Msg::Resize(w, h), now());
            let buf = draw(&app, w, h);
            if w >= 4 && h >= 4 {
                let inner = usize::from(w.min(80) - 2);
                for r in popup_rows(&buf) {
                    assert!(width(&r) <= inner, "{w}x{h}: {r:?}");
                }
            }
        }
    }
}

// ----- several machines ----------------------------------------------------------

/// The sample app with machine `nugget` known and its pass delivered.
fn with_nugget(app: &mut App, sessions: Vec<Session>, groups: Vec<Group>) {
    use crate::tui::app::HostId;
    app.add_host("nugget");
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
        Msg::status(
            HostId::remote("nugget"),
            StatusUpdate {
                sessions: Some(sessions),
                groups: Some(groups),
                snapshot: Some(snap),
                elapsed: Duration::from_millis(9),
                ..StatusUpdate::default()
            },
        ),
        now(),
    );
}

#[test]
fn only_this_machine_draws_exactly_as_before_a_machine_came_and_went() {
    for (w, h) in [(120, 30), (80, 24), (40, 12), (20, 6)] {
        let mut app = sample_app((w, h));
        let before = draw(&app, w, h);
        with_nugget(
            &mut app,
            vec![sess("a1", "getaway", Some("herald"), Status::Running)],
            vec![group("herald")],
        );
        assert_ne!(draw(&app, w, h), before, "{w}x{h}");
        assert!(app.remove_host(&crate::tui::app::HostId::remote("nugget")));
        app.update(Msg::Tick, now());
        // every cell and style
        assert_eq!(draw(&app, w, h), before, "{w}x{h}");
    }
}

#[test]
fn machine_rows_show_name_and_counts_and_indent_their_rows() {
    let mut app = sample_app((120, 30));
    // the same id as this machine's api (a1)
    with_nugget(
        &mut app,
        vec![
            sess("a1", "getaway", Some("herald"), Status::Running),
            sess("n2", "shell", None, Status::Idle),
        ],
        vec![group("herald")],
    );
    app.add_host("uplink");
    let buf = draw(&app, 120, 30);
    let s = screen(&buf);
    let lines = text(&buf);
    let local = &lines[usize::from(row_of(&buf, "▾ local"))];
    assert!(local.starts_with(" ▾ local "), "{s}");
    // every status of the machine, waiting first
    assert!(local.contains("◉ 1 ✕ 1 ● 1 ○ 1 ■ 1"), "{local}");
    let nugget = &lines[usize::from(row_of(&buf, "▾ nugget"))];
    assert!(nugget.contains("● 1 ○ 1"), "{nugget}");
    // no sessions there (never loaded)
    assert!(s.contains("▾ uplink  no sessions"), "{s}");
    // groups and their sessions are indented under their machine
    assert!(s.contains("   ▾ work (3)"), "{s}");
    assert!(s.contains("   ▾ herald (1)"), "{s}");
    let gw = lines.iter().position(|l| l.contains("● getaway")).unwrap();
    assert!(lines[gw].starts_with("   └─ ● getaway"), "{}", lines[gw]);
    // a machine with only ungrouped sessions next to a group: the
    // ungrouped header, as on one machine
    assert!(s.contains("   ▾ (ungrouped) (1)"), "{s}");
    // the header counts every machine
    assert!(lines[0].contains("● 2 running"), "{}", lines[0]);
    assert!(lines[0].contains("○ 2 idle"), "{}", lines[0]);
    // SESSIONS counts every machine's
    assert!(s.contains("SESSIONS 7"), "{s}");
}

#[test]
fn a_blank_line_separates_machines_but_not_the_first_from_the_top() {
    let mut app = sample_app((120, 40));
    with_nugget(
        &mut app,
        vec![sess("n1", "gateway", Some("hermes"), Status::Running)],
        vec![group("hermes")],
    );
    app.add_host("ubelix");
    let buf = draw(&app, 120, 40);
    let s = screen(&buf);
    let lines = text(&buf);
    let top = usize::from(app.areas().list_inner.y);
    let local = usize::from(row_of(&buf, "▾ local"));
    assert_eq!(local, top, "{s}");
    for name in ["▾ nugget", "▾ ubelix"] {
        let y = usize::from(row_of(&buf, name));
        // the list's half of the line above is empty
        let above: String = lines[y - 1].chars().take(40).collect();
        assert_eq!(above.trim(), "", "{name}:\n{s}");
        // and the line above that is the previous machine's last row
        assert!(
            !lines[y - 2]
                .chars()
                .take(40)
                .collect::<String>()
                .trim()
                .is_empty(),
            "{s}"
        );
    }
}

/// Line `y` carries the selection bar (reverse video up to the list's
/// right edge).
fn is_selected_line(app: &App, buf: &Buffer, y: u16) -> bool {
    let a = app.areas();
    buf[(a.list.width - 1, y)]
        .modifier
        .contains(Modifier::REVERSED)
}

#[test]
fn the_selection_stays_on_screen_with_gaps_between_machines() {
    for h in [8u16, 10, 12, 16] {
        let mut app = sample_app((120, h));
        with_nugget(
            &mut app,
            vec![
                sess("n1", "gateway", Some("hermes"), Status::Running),
                sess("n2", "shell", Some("hermes"), Status::Idle),
            ],
            vec![group("hermes")],
        );
        app.add_host("ubelix");
        let inner = app.areas().list_inner;
        for down in [true, false] {
            for _ in 0..app.rows.len() + 2 {
                key(&mut app, if down { KeyCode::Down } else { KeyCode::Up });
                let buf = draw(&app, 120, h);
                let y = selected_y(&app);
                assert!(
                    y >= inner.y && y < inner.y + inner.height,
                    "h {h}:\n{}",
                    screen(&buf)
                );
                // the selection bar is on that line
                assert!(
                    is_selected_line(&app, &buf, y),
                    "h {h} y {y}:\n{}",
                    screen(&buf)
                );
            }
        }
        // at the bottom the last row is on the last line
        key(&mut app, KeyCode::End);
        let buf = draw(&app, 120, h);
        assert_eq!(
            selected_y(&app),
            inner.y + inner.height - 1,
            "h {h}:\n{}",
            screen(&buf)
        );
    }
}

#[test]
fn a_machine_row_has_its_preview_and_footer() {
    use crate::tui::app::HostId;
    let mut app = sample_app((120, 30));
    with_nugget(
        &mut app,
        vec![sess("n1", "getaway", Some("herald"), Status::Running)],
        vec![group("herald")],
    );
    let i = app
        .rows
        .iter()
        .position(|r| matches!(r, Row::Host { host, .. } if *host == HostId::remote("nugget")))
        .unwrap();
    app.selected = i;
    app.update(Msg::Tick, now());
    let s = screen(&draw(&app, 120, 30));
    assert!(s.contains("Machine"), "{s}");
    assert!(s.contains("another machine"), "{s}");
    assert!(s.contains("expanded"), "{s}");
    assert!(s.contains("getaway"), "{s}");
    // the footer offers folding it
    assert!(s.contains("fold"), "{s}");
    key(&mut app, KeyCode::Char('h'));
    let s = screen(&draw(&app, 120, 30));
    assert!(s.contains("▸ nugget"), "{s}");
    assert!(s.contains("folded"), "{s}");
    assert!(s.contains("expand"), "{s}");
    // this machine's row
    app.selected = 0;
    app.update(Msg::Tick, now());
    let s = screen(&draw(&app, 120, 30));
    assert!(s.contains("this machine"), "{s}");
}

#[test]
fn another_machines_session_shows_its_own_state_and_preview() {
    use crate::tui::app::{HostId, PreviewError, SessionKey};
    let mut app = sample_app((120, 30));
    // the same id as this machine's api-tests (a2)
    let mut gw = sess("a2", "getaway", Some("herald"), Status::Idle);
    gw.status_detail = None;
    with_nugget(&mut app, vec![gw], vec![group("herald")]);
    let i = app
        .rows
        .iter()
        .position(|r| matches!(r, Row::Session { host, .. } if !host.is_local()))
        .unwrap();
    app.selected = i;
    app.update(Msg::Tick, now());
    app.update(
        Msg::preview(
            HostId::remote("nugget"),
            PreviewUpdate {
                id: "a2".into(),
                result: Err(PreviewError::Failed(
                    "not supported yet: a preview on nugget (another machine)".into(),
                )),
                activity: 0,
                captured_at_ms: WALL0,
                lines: 20,
                recorded: false,
            },
        ),
        now(),
    );
    assert!(
        app.preview
            .cache
            .contains_key(&SessionKey::new(HostId::remote("nugget"), "a2"))
    );
    let s = screen(&draw(&app, 120, 30));
    assert!(s.contains("preview failed: not supported yet"), "{s}");
    // its own fields, not this machine's a2 (api-tests, waiting)
    assert!(s.contains("│ getaway  ○ idle"), "{s}");
    assert!(s.contains("Group         herald"), "{s}");
    assert!(!s.contains("│ api-tests"), "{s}");
}

#[test]
fn machine_rows_draw_in_any_size() {
    for w in 0..70u16 {
        for h in [0u16, 1, 3, 8, 20] {
            let mut app = sample_app((w, h));
            with_nugget(
                &mut app,
                vec![sess("n1", "日本語のタイトル", Some("🚀"), Status::Waiting)],
                vec![group("🚀")],
            );
            app.add_host("a-very-long-machine-name_with_underscores");
            for _ in 0..12 {
                key(&mut app, KeyCode::Char('j'));
                let _ = draw(&app, w, h);
            }
        }
    }
}

mod golden;

// ----- machines of [hosts] (step 2B) ---------------------------------------------

mod machines {
    use super::*;
    use crate::core::api::{GroupCount, GroupSelection, Snapshot};
    use crate::core::hosts::{
        Cached, ClockOffset, Failure, Fetched, HostEvent, HostEventKind, HostState, Problem,
    };
    use crate::tui::app::HostId;

    mod details;

    fn failed(problem: Problem, open: bool) -> HostState {
        HostState::Failed(Failure {
            problem,
            detail:
                "ssh: connect to host nugget port 22: No route to host (a long reason that goes on)"
                    .into(),
            connection_open: open,
        })
    }

    fn ev(app: &mut App, name: &str, kind: HostEventKind) {
        app.update(
            Msg::host_event(HostEvent {
                host: name.into(),
                kind,
            }),
            now(),
        );
    }

    fn snap(sessions: &[Session], groups: &[Group]) -> Snapshot {
        Snapshot {
            version: env!("CARGO_PKG_VERSION").into(),
            all_groups: groups
                .iter()
                .map(|g| GroupCount {
                    name: g.name.clone(),
                    sessions: 1,
                    archived: 0,
                })
                .chain([GroupCount {
                    name: "other".into(),
                    sessions: 4,
                    archived: 2,
                }])
                .collect(),
            groups: groups.to_vec(),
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

    /// The sample app with machine `name` of [hosts], connected with one
    /// running session in group herald when `connected`.
    fn with_machine(app: &mut App, name: &str, state: HostState) {
        app.add_remote(
            name,
            name,
            GroupSelection::Groups(vec!["herald".into()]),
            None,
        );
        if state == HostState::Connected {
            ev(app, name, HostEventKind::State(HostState::Connected));
            let s = vec![sess("n1", "getaway", Some("herald"), Status::Running)];
            let f = Fetched {
                snapshot: snap(&s, &[group("herald")]),
                groups: GroupSelection::Groups(vec!["herald".into()]),
                call: Duration::from_millis(30),
                rtt: Duration::from_millis(12),
                clock: None,
                received_ms: WALL0,
            };
            ev(app, name, HostEventKind::Snapshot(Box::new(f)));
        }
        ev(app, name, HostEventKind::State(state));
    }

    fn states() -> Vec<(HostState, &'static str)> {
        vec![
            (HostState::NotConnected, "not connected · ⏎ connects"),
            (HostState::Waiting, "waiting to connect"),
            (HostState::Connecting, "connecting… touch your key"),
            (HostState::Connected, "connected · 12 ms"),
            (HostState::Lost, "⚠ connection lost · ⏎ reconnects"),
            (failed(Problem::Unreachable, false), "⚠ unreachable"),
            (failed(Problem::LoginFailed, false), "⚠ login failed"),
            (failed(Problem::UnknownHostKey, false), "⚠ unknown host key"),
            (
                failed(Problem::AgentSwarmMissing, true),
                "⚠ agent-swarm not found",
            ),
            (failed(Problem::NeedsUpdate, true), "⚠ needs update"),
            (failed(Problem::TimedOut, false), "⚠ timed out"),
            (failed(Problem::SshMissing, false), "⚠ ssh not found"),
            (failed(Problem::Error, true), "⚠ error"),
        ]
    }

    fn host_line(buf: &Buffer, name: &str) -> String {
        let lines = text(buf);
        let i = lines
            .iter()
            .position(|l| l.contains(&format!("▾ {name}")) || l.contains(&format!("▸ {name}")))
            .unwrap_or_else(|| panic!("no row of {name}:\n{}", lines.join("\n")));
        // (the list's part of the line)
        lines[i].split('│').next().unwrap_or("").to_string()
    }

    #[test]
    fn a_machine_row_shows_its_state_in_words_in_every_state() {
        for (state, words) in states() {
            let mut app = sample_app((120, 30));
            with_machine(&mut app, "nugget", state.clone());
            let buf = draw(&app, 120, 30);
            let l = host_line(&buf, "nugget");
            assert!(l.contains(&format!("nugget  {words}")), "{state:?}: {l}");
        }
    }

    #[test]
    fn a_connected_machine_row_has_its_counts_right() {
        let mut app = sample_app((120, 30));
        with_machine(&mut app, "nugget", HostState::Connected);
        let l = host_line(&draw(&app, 120, 30), "nugget");
        assert!(l.trim_end().ends_with("● 1"), "{l}");
        // the header counts it
        let s = screen(&draw(&app, 120, 30));
        assert!(s.contains("● 2 running"), "{s}");
    }

    #[test]
    fn narrow_machine_rows_keep_the_name_longest_then_the_state() {
        let name = "nugget";
        let mut app = sample_app((120, 30));
        with_machine(&mut app, name, HostState::Connected);
        // wide: name, state with its round trip, counts
        let l = host_line(&draw(&app, 120, 30), name);
        assert!(l.contains("connected · 12 ms") && l.contains("● 1"), "{l}");
        // the list narrows (a narrow screen: the list alone)
        let mut seen_counts_only_with_state = true;
        for w in (8..60u16).rev() {
            app.update(Msg::Resize(w, 30), now());
            let buf = draw(&app, w, 30);
            let l = host_line(&buf, &name[..1]);
            let has_counts = l.contains("● 1");
            let has_state = l.contains("connected");
            if has_counts && !has_state {
                seen_counts_only_with_state = false;
            }
            if has_state {
                assert!(l.contains(name), "{w}: {l}");
            }
            assert!(width(&l) <= usize::from(w), "{w}: {l}");
        }
        assert!(seen_counts_only_with_state, "counts outlived the state");
        // very narrow: still the start of the name
        app.update(Msg::Resize(12, 30), now());
        let l = host_line(&draw(&app, 12, 30), "nug");
        assert!(!l.contains("connected"), "{l}");
    }

    #[test]
    fn machine_rows_draw_in_every_state_at_any_width_with_long_and_wide_names() {
        for (state, _) in states() {
            for name in [
                "nugget",
                "a-very-long-machine-name_with_underscores",
                "日本語のマシン",
            ] {
                for w in [0u16, 1, 5, 12, 20, 40, 80, 160] {
                    let mut app = sample_app((w, 20));
                    with_machine(&mut app, name, state.clone());
                    let buf = draw(&app, w, 20);
                    for l in text(&buf) {
                        assert!(width(&l) <= usize::from(w), "{state:?} {name} {w}: {l}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_machine_rows_preview_tells_all_about_its_connection() {
        let mut app = sample_app((140, 40));
        with_machine(&mut app, "nugget", failed(Problem::LoginFailed, false));
        let i = app
            .rows
            .iter()
            .position(|r| matches!(r, Row::Host { host, .. } if *host == HostId::remote("nugget")))
            .unwrap();
        app.selected = i;
        app.update(Msg::Tick, now());
        let s = screen(&draw(&app, 140, 40));
        assert!(s.contains("SSH"), "{s}");
        assert!(s.contains("⚠ login failed"), "{s}");
        assert!(s.contains("No route to host"), "{s}");
        assert!(s.contains("a long reason that goes on"), "full reason: {s}");
        assert!(s.contains("agent-swarm host connect nugget"), "{s}");
        assert!(s.contains("never (since this start)"), "{s}");
        assert!(s.contains("Its sessions show once it is connected."), "{s}");
        // the footer: connect (Enter), groups not yet known
        assert!(s.contains("connect"), "{s}");
        // connected: version, round trip, groups, missing ones
        let mut app = sample_app((140, 40));
        app.add_remote(
            "nugget",
            "me@nugget",
            GroupSelection::Groups(vec!["herald".into(), "gone".into()]),
            None,
        );
        ev(
            &mut app,
            "nugget",
            HostEventKind::State(HostState::Connected),
        );
        let sessions = vec![sess("n1", "getaway", Some("herald"), Status::Running)];
        let mut sn = snap(&sessions, &[group("herald")]);
        sn.version = "0.0.1".into();
        sn.host.hostname = "nug.lan".into();
        sn.error = None;
        let f = Fetched {
            snapshot: sn,
            groups: GroupSelection::Groups(vec!["herald".into(), "gone".into()]),
            call: Duration::from_millis(30),
            rtt: Duration::from_millis(12),
            clock: Some(ClockOffset::from_ms(-300_000)),
            received_ms: WALL0 - 5000,
        };
        ev(&mut app, "nugget", HostEventKind::Snapshot(Box::new(f)));
        // (the picker does not open: groups are chosen)
        let i = app
            .rows
            .iter()
            .position(|r| matches!(r, Row::Host { host, .. } if *host == HostId::remote("nugget")))
            .unwrap();
        app.selected = i;
        app.update(Msg::Tick, now());
        app.flash = None;
        let s = screen(&draw(&app, 140, 40));
        assert!(s.contains("me@nugget"), "{s}");
        assert!(s.contains("12 ms"), "{s}");
        assert!(s.contains("0.0.1"), "{s}");
        assert!(s.contains("it runs agent-swarm 0.0.1, this machine"), "{s}");
        assert!(s.contains("nug.lan"), "{s}");
        assert!(s.contains("1 of 2 groups"), "{s}");
        assert!(s.contains("not there: gone"), "{s}");
        assert!(s.contains("300s behind this machine"), "{s}");
        assert!(s.contains("5s ago"), "{s}");
        assert!(s.contains("disconnect"), "{s}");
        assert!(s.contains("groups"), "{s}");
    }

    #[test]
    fn cached_rows_are_dimmed_with_their_age_and_not_counted() {
        let mut app = sample_app((120, 30));
        let before = screen(&draw(&app, 120, 30));
        app.add_remote("nugget", "nugget", GroupSelection::All, None);
        let sessions = vec![sess("n1", "getaway", Some("herald"), Status::Running)];
        ev(
            &mut app,
            "nugget",
            HostEventKind::Cached(Box::new(Cached {
                snapshot: snap(&sessions, &[group("herald")]),
                saved_ms: WALL0 - 240_000,
                age: Duration::from_secs(240),
                clock: None,
            })),
        );
        ev(
            &mut app,
            "nugget",
            HostEventKind::State(HostState::NotConnected),
        );
        let buf = draw(&app, 120, 30);
        let l = host_line(&buf, "nugget");
        assert!(l.contains("as of 4m ago"), "{l}");
        let gw = row_of(&buf, "getaway");
        let x = text(&buf)[usize::from(gw)].find("getaway").unwrap();
        let cell = &buf[(u16::try_from(x).unwrap(), gw)];
        assert_eq!(
            cell.fg,
            crate::tui::theme::faint().fg.unwrap_or_default(),
            "dimmed"
        );
        // the header counts this machine's only (as before)
        let header = |s: &str| s.lines().next().unwrap_or("").to_string();
        assert_eq!(header(&screen(&buf)), header(&before));
    }

    #[test]
    fn a_not_connected_machines_session_preview_says_so() {
        let mut app = sample_app((120, 30));
        app.add_remote("nugget", "nugget", GroupSelection::All, None);
        let sessions = vec![sess("n1", "getaway", Some("herald"), Status::Running)];
        ev(
            &mut app,
            "nugget",
            HostEventKind::Cached(Box::new(Cached {
                snapshot: snap(&sessions, &[group("herald")]),
                saved_ms: WALL0,
                age: Duration::ZERO,
                clock: None,
            })),
        );
        let i = app
            .rows
            .iter()
            .position(|r| matches!(r, Row::Session { host, .. } if !host.is_local()))
            .unwrap();
        app.selected = i;
        app.update(Msg::Tick, now());
        let s = screen(&draw(&app, 120, 30));
        assert!(
            s.contains("nugget is not connected: its output shows once"),
            "{s}"
        );
        // a stopped one, connected: what it is (Enter starts it)
        let mut app = sample_app((120, 30));
        app.add_remote("nugget", "nugget", GroupSelection::All, None);
        ev(
            &mut app,
            "nugget",
            HostEventKind::State(HostState::Connected),
        );
        let sessions = vec![sess("deadbeef99", "old", None, Status::Stopped)];
        let f = Fetched {
            snapshot: snap(&sessions, &[]),
            groups: GroupSelection::All,
            call: Duration::ZERO,
            rtt: Duration::ZERO,
            clock: None,
            received_ms: WALL0,
        };
        ev(&mut app, "nugget", HostEventKind::Snapshot(Box::new(f)));
        let i = app
            .rows
            .iter()
            .position(|r| matches!(r, Row::Session { host, .. } if !host.is_local()))
            .unwrap();
        app.selected = i;
        app.update(Msg::Tick, now());
        let s = screen(&draw(&app, 120, 30));
        assert!(s.contains("Not running"), "{s}");
        // (it starts from here now: no hint to start it there)
        assert!(!s.contains("session start"), "{s}");
        assert!(!s.contains("not supported yet"), "{s}");
    }

    #[test]
    fn an_archived_session_there_says_to_unarchive_it_with_its_machine() {
        let mut app = sample_app((120, 30));
        app.add_remote("nugget", "nugget", GroupSelection::All, None);
        ev(
            &mut app,
            "nugget",
            HostEventKind::State(HostState::Connected),
        );
        let mut s = sess("cafe0123456", "ancient", None, Status::Stopped);
        s.archived_at = Some(WALL0 - 1000);
        let f = Fetched {
            snapshot: snap(&[s], &[]),
            groups: GroupSelection::All,
            call: Duration::ZERO,
            rtt: Duration::ZERO,
            clock: None,
            received_ms: WALL0,
        };
        ev(&mut app, "nugget", HostEventKind::Snapshot(Box::new(f)));
        key(&mut app, KeyCode::Char('A'));
        let i = app
            .rows
            .iter()
            .position(|r| matches!(r, Row::Session { host, .. } if !host.is_local()))
            .unwrap();
        app.selected = i;
        app.update(Msg::Tick, now());
        let s = screen(&draw(&app, 120, 30));
        assert!(
            s.contains("agent-swarm -H nugget session unarchive cafe0123"),
            "{s}"
        );
    }

    #[test]
    fn the_group_picker_draws_its_lines_ticks_and_errors() {
        let mut app = sample_app((100, 30));
        app.add_remote("nugget", "nugget", GroupSelection::Nothing, None);
        ev(
            &mut app,
            "nugget",
            HostEventKind::State(HostState::Connected),
        );
        let f = Fetched {
            snapshot: snap(&[], &[group("herald"), group("日本語")]),
            groups: GroupSelection::Nothing,
            call: Duration::ZERO,
            rtt: Duration::ZERO,
            clock: None,
            received_ms: WALL0,
        };
        ev(&mut app, "nugget", HostEventKind::Snapshot(Box::new(f)));
        assert!(screen(&draw(&app, 100, 30)).contains("Groups shown of nugget"));
        let rows = popup_rows(&draw(&app, 100, 30));
        let all = rows.join("\n");
        assert!(all.contains("Choose which groups"), "{all}");
        assert!(all.contains("▶ [ ] all groups, also new ones"), "{all}");
        assert!(all.contains("[ ] herald  1"), "{all}");
        assert!(all.contains("[ ] 日本語  1"), "{all}");
        assert!(all.contains("[ ] other  4 · 2 archived"), "{all}");
        assert!(
            all.contains("Space tick · Enter save · Esc cancel"),
            "{all}"
        );
        key(&mut app, KeyCode::Char(' '));
        let all = popup_rows(&draw(&app, 100, 30)).join("\n");
        assert!(all.contains("[x] herald"), "{all}");
        // a failed save
        key(&mut app, KeyCode::Enter);
        app.update(
            Msg::HostGroupsSaved {
                req: match &app.mode {
                    crate::tui::app::Mode::Dialog(crate::tui::app::Dialog::Groups(p)) => {
                        p.busy.unwrap()
                    }
                    m => panic!("{m:?}"),
                },
                host: "nugget".into(),
                groups: GroupSelection::All,
                result: Err("config.toml is read-only".into()),
            },
            now(),
        );
        let all = popup_rows(&draw(&app, 100, 30)).join("\n");
        assert!(all.contains("config.toml is read-only"), "{all}");
        // any size
        for w in 0..60u16 {
            for h in [0u16, 3, 6, 12] {
                let buf = draw(&app, w, h);
                for l in text(&buf) {
                    assert!(width(&l) <= usize::from(w), "{w}x{h}: {l}");
                }
            }
        }
    }

    #[test]
    fn the_keys_screen_lists_the_machine_actions_only_with_machines() {
        let mut app = sample_app((120, 60));
        key(&mut app, KeyCode::Char('?'));
        let rows = popup_rows(&draw(&app, 120, 60)).join("\n");
        assert!(!rows.contains("Connect / disconnect machine"), "{rows}");
        let mut app = sample_app((120, 60));
        app.add_remote("nugget", "nugget", GroupSelection::All, None);
        key(&mut app, KeyCode::Char('?'));
        let rows = popup_rows(&draw(&app, 120, 60)).join("\n");
        assert!(rows.contains("Connect / disconnect machine"), "{rows}");
        assert!(rows.contains("Groups shown of a machine"), "{rows}");
    }

    /// The sample app with nugget's cached session `getaway` selected,
    /// then these events of nugget.
    fn cached_getaway(events: Vec<HostEventKind>) -> App {
        let mut app = sample_app((160, 30));
        app.add_remote("nugget", "nugget", GroupSelection::All, None);
        let sessions = vec![sess("n1", "getaway", Some("herald"), Status::Running)];
        ev(
            &mut app,
            "nugget",
            HostEventKind::Cached(Box::new(Cached {
                snapshot: snap(&sessions, &[group("herald")]),
                saved_ms: WALL0 - 240_000,
                age: Duration::from_secs(240),
                clock: None,
            })),
        );
        for e in events {
            ev(&mut app, "nugget", e);
        }
        let i = app
            .rows
            .iter()
            .position(|r| matches!(r, Row::Session { host, .. } if !host.is_local()))
            .unwrap();
        app.selected = i;
        app.update(Msg::Tick, now());
        app
    }

    #[test]
    fn the_preview_of_a_machine_not_live_says_why_in_its_own_words() {
        let connects = "its output shows once it is connected";
        let cases: Vec<(Vec<HostEventKind>, &str, bool)> = vec![
            (vec![], "nugget is not connected", true),
            (
                vec![HostEventKind::State(HostState::Lost)],
                "the connection to nugget was lost",
                true,
            ),
            (
                vec![HostEventKind::State(HostState::Connecting)],
                "nugget is connecting",
                true,
            ),
            (
                vec![HostEventKind::State(failed(Problem::Unreachable, false))],
                "nugget: unreachable",
                true,
            ),
            (
                vec![HostEventKind::State(failed(
                    Problem::AgentSwarmMissing,
                    true,
                ))],
                "nugget: agent-swarm not found",
                false,
            ),
            (
                vec![HostEventKind::State(HostState::Connected)],
                "nugget is connected, waiting for its first answer",
                false,
            ),
            (
                vec![
                    HostEventKind::State(HostState::Connected),
                    HostEventKind::WorkerDied("boom".into()),
                ],
                "nugget is no longer watched (boom): restart agent-swarm",
                false,
            ),
        ];
        for (events, words, connecting_helps) in cases {
            let app = cached_getaway(events);
            let s = screen(&draw(&app, 160, 30));
            assert!(s.contains(words), "{words}:\n{s}");
            assert_eq!(s.contains(connects), connecting_helps, "{words}:\n{s}");
        }
    }

    #[test]
    fn a_capture_kept_from_before_says_its_age_in_that_machines_clock() {
        // captured while connected (its clock 600 s ahead), shown once lost
        let mut app = sample_app((160, 30));
        app.add_remote("nugget", "nugget", GroupSelection::All, None);
        ev(
            &mut app,
            "nugget",
            HostEventKind::State(HostState::Connected),
        );
        let sessions = vec![sess("n1", "getaway", Some("herald"), Status::Running)];
        let f = Fetched {
            snapshot: snap(&sessions, &[group("herald")]),
            groups: GroupSelection::All,
            call: Duration::ZERO,
            rtt: Duration::ZERO,
            clock: Some(ClockOffset::from_ms(600_000)),
            received_ms: WALL0,
        };
        ev(&mut app, "nugget", HostEventKind::Snapshot(Box::new(f)));
        let i = app
            .rows
            .iter()
            .position(|r| matches!(r, Row::Session { host, .. } if !host.is_local()))
            .unwrap();
        app.selected = i;
        app.update(Msg::Tick, now());
        app.update(
            Msg::preview(
                HostId::remote("nugget"),
                PreviewUpdate {
                    id: "n1".into(),
                    result: Ok(crate::tui::ansi::parse("kept")),
                    activity: 0,
                    captured_at_ms: WALL0 - 120_000,
                    lines: 20,
                    recorded: false,
                },
            ),
            now(),
        );
        ev(&mut app, "nugget", HostEventKind::State(HostState::Lost));
        let s = screen(&draw(&app, 160, 30));
        assert!(s.contains("captured 2m ago"), "{s}");
    }

    #[test]
    fn its_sessions_ages_are_of_its_clock_ahead_or_behind() {
        for offset_s in [600i64, -600] {
            let mut app = sample_app((160, 60));
            app.add_remote("nugget", "nugget", GroupSelection::All, None);
            ev(
                &mut app,
                "nugget",
                HostEventKind::State(HostState::Connected),
            );
            let mut gw = sess("n1", "getaway", Some("herald"), Status::Running);
            // active 3 minutes ago there
            gw.last_activity_at = Some(WALL0 + offset_s * 1000 - 180_000);
            let mut sn = snap(&[gw], &[group("herald")]);
            sn.panes = None;
            let f = Fetched {
                snapshot: sn,
                groups: GroupSelection::All,
                call: Duration::ZERO,
                rtt: Duration::ZERO,
                clock: Some(ClockOffset::from_ms(offset_s * 1000)),
                received_ms: WALL0,
            };
            ev(&mut app, "nugget", HostEventKind::Snapshot(Box::new(f)));
            let i = app
                .rows
                .iter()
                .position(|r| matches!(r, Row::Session { host, .. } if !host.is_local()))
                .unwrap();
            app.selected = i;
            app.update(Msg::Tick, now());
            let s = screen(&draw(&app, 160, 60));
            assert!(s.contains("active 3m ago"), "{offset_s}:\n{s}");
            // its group's preview lists it with the same age
            let g = app
                .rows
                .iter()
                .position(|r| matches!(r, Row::Group { host, .. } if !host.is_local()))
                .unwrap();
            app.selected = g;
            app.update(Msg::Tick, now());
            let s = screen(&draw(&app, 160, 60));
            assert!(s.contains("running · 3m"), "{offset_s}:\n{s}");
        }
    }
}

// ----- actions on other machines (phase 3) ---------------------------------

mod phase3;

#[test]
fn dialogs_about_another_machines_row_name_it_in_their_title() {
    use crate::tui::app::{ForkField, ForkForm, Prompt};
    use crate::tui::input::TextInput;
    let prompt = |host: HostId| Prompt {
        host,
        id: "a".into(),
        session_title: "getaway".into(),
        input: TextInput::new("getaway"),
        error: None,
        busy: None,
        completion: None,
    };
    let fork = |host: HostId| ForkForm {
        host,
        source: ("a".into(), "getaway".into()),
        title: TextInput::new("getaway-fork"),
        group: TextInput::new(""),
        start: true,
        focus: ForkField::Title,
        error: None,
        busy: None,
    };
    for (remote, on) in [(false, ""), (true, " on nugget")] {
        let host = || {
            if remote {
                HostId::remote("nugget")
            } else {
                HostId::Local
            }
        };
        let dialogs = [
            (Dialog::Rename(prompt(host())), "Rename 'getaway'"),
            (Dialog::Move(prompt(host())), "Move to group 'getaway'"),
            (
                Dialog::RenameGroup(prompt(host())),
                "Rename group 'getaway'",
            ),
            (Dialog::Fork(fork(host())), "Fork 'getaway'"),
        ];
        for (d, title) in dialogs {
            let mut app = sample_app((120, 30));
            app.mode = Mode::Dialog(d);
            let s = screen(&draw(&app, 120, 30));
            assert!(s.contains(&format!(" {title}{on} ")), "{title}{on}: {s}");
        }
    }
}
