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
        no_color: false,
        // the tests below assume the terminal theme; the agent-deck one
        // has its own tests
        theme: Theme::Terminal,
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
    // sessions hang off their group as a tree, the child one level deeper
    let api = lines.iter().position(|l| l.contains("├─ ● api ")).unwrap();
    assert!(
        lines[api + 1].contains("│  └─ ◐ api-tests"),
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
    assert!(top.contains("◐ 1 waiting"), "{top}");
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
    for (open, w) in [('m', 64u16), ('R', 64), ('n', 76)] {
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
        let lines = error_lines(Some(&clash.to_string()), w);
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
    assert!(s.contains("MAIN SCREEN"), "{s}");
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
        "◐ 1 waiting",
        "● 1 running",
        "○ 1 idle",
        "✕ 1 error",
        "■ 1 stopped",
    ] {
        assert!(top.contains(want), "{want}: {top}");
    }
    assert!(top.find("waiting") < top.find("running"), "{top}");
    // the glyphs carry the status colour, the words the default one
    assert_eq!(cells_of(&buf, 0, "◐ 1")[0].fg, Color::Yellow);
    assert_eq!(cells_of(&buf, 0, "✕ 1")[0].fg, Color::Red);
    assert_eq!(cells_of(&buf, 0, "● 1")[0].fg, Color::Green);
    assert!(
        cells_of(&buf, 0, "1 waiting")
            .iter()
            .all(|c| c.fg == Color::Reset)
    );
    // chips: "All" is active (reverse video), the others are not
    let chips = &lines[1];
    assert!(chips.contains(" All 5 "), "{chips}");
    assert!(
        cells_of(&buf, 1, " All 5 ")
            .iter()
            .all(|c| c.modifier.contains(Modifier::REVERSED))
    );
    for chip in ["◐ 1", "● 1", "○ 1", "✕ 1", "■ 1"] {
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
    assert!(chips.contains(" ◐ waiting 1 "), "{chips}");
    assert!(chips.contains("Esc clears"), "{chips}");
    // reverse video in the default colours: the strongest contrast in any
    // theme (a yellow chip would be faint on a light one)
    let active = cells_of(&buf, 1, " ◐ waiting 1 ");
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
    assert!(lines[0].contains(" ◐ waiting "), "{}", lines[0]);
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
    assert!(top.contains("◐1 ●1 ○1 ✕1 ■1"), "{top}");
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
    assert!(row("kid-two").starts_with("│  └─ ◐ kid-two"), "{lines:?}");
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
    assert!(has("└─ ◐ kid-two"), "{lines:?}");
    assert!(has("   └─ ○ grandkid"), "{lines:?}");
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
    assert!(line.contains("◐1 ●1"), "{line}");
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
    assert!(s.contains("◐ api-tests"), "{s}");
    assert!(s.contains("expand"), "{s}");
    // on a not-selected row the badges keep their colours
    key(&mut app, KeyCode::Up);
    let buf = draw(&app, 100, 30);
    let y = row_of(&buf, "▸ work (3)");
    assert_eq!(cells_of(&buf, y, "◐1")[0].fg, Color::Yellow);
    assert_eq!(cells_of(&buf, y, "●1")[0].fg, Color::Green);
}

#[test]
fn the_selection_is_a_bar_that_keeps_the_glyph_colour() {
    let mut app = sample_app((100, 30));
    key(&mut app, KeyCode::Down); // work header
    key(&mut app, KeyCode::Down); // api (running)
    let buf = draw(&app, 100, 30);
    let a = app.areas();
    let y = row_of(&buf, "├─ ● api ");
    assert_eq!(buf[(0, y)].symbol(), "›");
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
    // waiting and error titles are bold, others not
    let y = row_of(&buf, "api-tests");
    assert!(
        cells_of(&buf, y, "api-tests")
            .iter()
            .all(|c| c.modifier.contains(Modifier::BOLD))
    );
    let y = row_of(&buf, "docs");
    assert!(
        cells_of(&buf, y, "docs")
            .iter()
            .all(|c| !c.modifier.contains(Modifier::BOLD))
    );
}

/// Footer hints from most to least important.
const HINT_PRIORITY: [&str; 16] = [
    "keys", "quit", "attach", "new", "filter", "start", "stop", "status", "waiting", "delete",
    "restart", "rename", "move", "child", "ack", "archived",
];

#[test]
fn footer_hints_degrade_by_importance() {
    let mut previous = usize::MAX;
    for w in [220u16, 170, 120, 100, 80, 60, 40, 24] {
        let app = sample_app((w, 30));
        let buf = draw(&app, w, 30);
        let footer = text(&buf).last().unwrap().clone();
        let words: Vec<&str> = footer.split_whitespace().collect();
        let shown: Vec<bool> = HINT_PRIORITY.iter().map(|h| words.contains(h)).collect();
        assert!(shown[0] && shown[1], "keys and quit always: {footer:?}");
        let n = shown.iter().filter(|s| **s).count();
        assert!(
            shown.iter().take(n).all(|s| *s),
            "least important dropped first at {w}: {footer:?}"
        );
        assert!(n <= previous, "{w}: {footer:?}");
        previous = n;
        // key caps are chips: the key in reverse video
        let y = buf.area.height - 1;
        let q = cells_of(&buf, y, " q ");
        assert!(q.iter().all(|c| c.modifier.contains(Modifier::REVERSED)));
        // keys and quit sit at the right edge
        assert!(footer.trim_end().ends_with("quit"), "{footer:?}");
        if w >= 220 {
            assert_eq!(n, HINT_PRIORITY.len(), "{footer:?}");
        }
        if w <= 40 {
            assert!(n < 6, "{footer:?}");
        }
    }
    // a group row: Enter folds it
    let mut app = sample_app((120, 30));
    key(&mut app, KeyCode::Down);
    let footer = text(&draw(&app, 120, 30)).last().unwrap().clone();
    assert!(footer.contains("⏎  fold"), "{footer}");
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
    for g in ["◐", "●", "○", "■", "✕"] {
        assert!(s.contains(g), "{g}:\n{s}");
    }
    // attention: bold titles; the selection and chips: reverse video
    let y = row_of(&buf, "api-tests");
    assert!(
        cells_of(&buf, y, "api-tests")[0]
            .modifier
            .contains(Modifier::BOLD)
    );
    let y = row_of(&buf, "›");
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
    for action in [
        "start and attach",
        "start in the background",
        "rename",
        "delete",
    ] {
        assert!(s.contains(action), "{action}:\n{s}");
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

/// The rows inside the first popup frame on screen (between its borders).
fn popup_rows(buf: &Buffer) -> Vec<String> {
    let (x0, y0) = find(buf, "╭").expect("a popup");
    let x1 = (x0 + 1..buf.area.width)
        .find(|x| buf[(*x, y0)].symbol() == "╮")
        .expect("its right corner");
    (y0 + 1..buf.area.height)
        .take_while(|y| buf[(x0, *y)].symbol() == "│")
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
    let states: [fn() -> App; 4] = [
        || {
            let mut a = sample_app((120, 40));
            key(&mut a, KeyCode::Down);
            key(&mut a, KeyCode::Down);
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
            k.is_reserved() || km.lookup(Scope::List, *k).is_some(),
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
    let mut app = sample_app((120, 60));
    key(&mut app, KeyCode::Char('?'));
    let rows = popup_rows(&draw(&app, 120, 60));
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
    for title in ["MAIN SCREEN", "WHILE TYPING A FILTER"] {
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
    let app = with_keys(sample_app((220, 30)), keys);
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
    assert!(footer.contains(" N  new   s  start"), "{footer}");
    assert!(footer.contains(" m  move  │   /  filter"), "{footer}");
    // the chip is a key cap (reverse video)
    let y = buf.area.height - 1;
    assert!(
        cells_of(&buf, y, " ^r ")
            .iter()
            .all(|c| c.modifier.contains(Modifier::REVERSED))
    );
    // the same with the defaults, for comparison
    let footer = text(&draw(&sample_app((220, 30)), 220, 30))
        .last()
        .unwrap()
        .clone();
    assert!(
        footer.contains(" m  move   a  ack  │   /  filter"),
        "{footer}"
    );

    // the preview's action list follows: rebound keys, no row for unbound ones
    let mut app = with_keys(sample_app((120, 40)), keys);
    let buf = draw(&app, 120, 40);
    let lines = text(&buf);
    let at = |t: &str| {
        lines
            .iter()
            .position(|l| l.contains(t))
            .unwrap_or_else(|| panic!("{t}:\n{}", screen(&buf)))
    };
    assert!(lines[at("start and attach")].contains(" ⏎ "));
    assert_eq!(at("rename"), at("start in the background") + 1, "no hole");
    assert!(!screen(&buf).contains("new child session"));
    // a group's actions too
    key(&mut app, KeyCode::Down);
    let s = screen(&draw(&app, 120, 40));
    assert!(s.contains(" N  new session here"), "{s}");
    // the keys screen shows the unbound ones (marked as changed)
    let mut app = with_keys(sample_app((120, 60)), keys);
    key(&mut app, KeyCode::F(1));
    let rows = popup_rows(&draw(&app, 120, 60));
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
                let Mode::Dialog(crate::tui::app::Dialog::Confirm(c)) = &app.mode else {
                    panic!("no confirm dialog");
                };
                let pw = 60u16.min(w);
                let msg = wrap(
                    &[Line::from(c.message.as_str())],
                    usize::from(pw.saturating_sub(2)),
                );
                let area = Rect::new(0, 0, w, h);
                let r = centered(area, pw, u16::try_from(msg.len() + 4).unwrap());
                let buf = draw(&app, w, h);
                let s = screen(&buf);
                for y in r.y + 1..r.y + r.height - 1 {
                    for x in [r.x, r.x + r.width - 1] {
                        assert_eq!(buf[(x, y)].symbol(), "│", "{w}x{h} ({x},{y}):\n{s}");
                    }
                }
                if r.height >= 3 && pw >= 14 {
                    let row = &text(&buf)[usize::from(r.y + r.height - 2)];
                    assert!(row.contains("[y]es   [N]o"), "{w}x{h}:\n{s}");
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
    let (x0, y0) = find(buf, "╭")?;
    let x1 = (x0 + 1..buf.area.width).find(|x| buf[(*x, y0)].symbol() == "╮")?;
    let y1 = (y0 + 1..buf.area.height).find(|y| buf[(x0, *y)].symbol() == "╰")?;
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
    let glyphs = ["◌", "●", "◐", "○", "■", "✕"];
    let mut popups = 0;
    for (name, mut app) in deck_states() {
        for (w, h) in [(120u16, 35u16), (60, 20), (40, 12)] {
            app.update(Msg::Resize(w, h), now());
            let buf = draw(&app, w, h);
            let popup = popup_rect(&buf);
            popups += usize::from(popup.is_some());
            let at = |x: u16, y: u16| format!("{name} {w}x{h} at {x},{y}:\n{}", screen(&buf));
            for (x, y) in chrome_cells(&app, &buf) {
                let c = &buf[(x, y)];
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
    // the marker, the guide and the glyph stay on the background
    let (marker, guide) = (&buf[(0, y)], &buf[(1, y)]);
    assert_eq!(marker.symbol(), "›");
    assert_eq!((marker.fg, marker.bg), (ACCENT, BG));
    assert!(marker.modifier.contains(Modifier::BOLD));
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
    let waiting = cells_of(&buf, 1, " ◐ waiting 1 ");
    assert!(waiting.iter().all(|c| (c.fg, c.bg) == (BG, YELLOW)));
    assert!(cells_of(&buf, 1, " All 5 ").iter().all(|c| c.bg == SURFACE));
    // the keybinding screen: a purple frame on the surface, a key cap on
    // the selection bar stands out from it
    key(&mut app, KeyCode::Esc);
    key(&mut app, KeyCode::Char('?'));
    let buf = draw(&app, 120, 35);
    let r = popup_rect(&buf).unwrap();
    assert_eq!((buf[(r.x, r.y)].fg, buf[(r.x, r.y)].bg), (PURPLE, SURFACE));
    let y = row_of(&buf, "› Move down");
    let cap = cells_of(&buf, y, " j ");
    assert!(cap.iter().all(|c| (c.fg, c.bg) == (ACCENT, SURFACE_DARK)));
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
            assert!(
                plain
                    .content
                    .iter()
                    .any(|c| c.modifier.contains(Modifier::REVERSED))
            );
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
