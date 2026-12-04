//! What the screen offers for another machine's rows (section 8.2): the
//! footer follows its state, the new-session dialog's machine field, the
//! recover banner across machines.

use super::*;
use crate::core::api::{ConfigInfo, GroupSelection, Snapshot};
use crate::core::hosts::{Fetched, HostEvent, HostEventKind, HostState};
use crate::core::recover::RecoverSummary;

fn ev(app: &mut App, kind: HostEventKind) {
    app.update(
        Msg::host_event(HostEvent {
            host: "nugget".into(),
            kind,
        }),
        now(),
    );
}

/// The sample app with nugget connected: `getaway` running, `cold`
/// stopped (group herald), `recover` sessions to recover there.
fn with_nugget(recover: usize) -> App {
    let mut app = sample_app((160, 40));
    let shown = GroupSelection::Groups(vec!["herald".into()]);
    app.add_remote("nugget", "nugget", shown.clone(), None);
    ev(&mut app, HostEventKind::State(HostState::Connected));
    let s = vec![
        sess("n1", "getaway", Some("herald"), Status::Running),
        sess("n2", "cold", Some("herald"), Status::Stopped),
    ];
    let snapshot = Snapshot {
        config: ConfigInfo {
            default_tool: "codex".into(),
            default_account: None,
            tools: vec!["claude".into(), "shell".into(), "codex".into()],
            accounts: vec![],
        },
        groups: vec![group("herald")],
        sessions: s.clone(),
        panes: Some(TmuxSnapshot {
            server_running: true,
            taken_at_ms: WALL0,
            sessions: s
                .iter()
                .filter(|s| s.status.is_live())
                .map(|s| (s.tmux_session.clone(), pane(&s.tmux_session)))
                .collect::<HashMap<_, _>>(),
            server_start: None,
            server_pid: None,
        }),
        recover: RecoverSummary {
            count: recover,
            after_server_exit: false,
        },
        ..Snapshot::default()
    };
    ev(
        &mut app,
        HostEventKind::Snapshot(Box::new(Fetched {
            snapshot,
            groups: shown,
            call: Duration::ZERO,
            rtt: Duration::from_millis(12),
            clock: None,
            received_ms: WALL0,
        })),
    );
    app.mode = crate::tui::app::Mode::Normal;
    app.flash = None;
    app
}

fn select_nug(app: &mut App, title: &str) {
    let i = app
        .rows
        .iter()
        .position(|r| {
            matches!(r, Row::Session { host, .. } if !host.is_local())
                && app.row_session(r).is_some_and(|s| s.title == title)
        })
        .unwrap();
    app.selected = i;
    app.update(Msg::Tick, now());
}

/// The footer, one space between words (the key caps are padded).
fn footer_line(app: &App) -> String {
    let l = text(&draw(app, 220, 40)).last().unwrap().clone();
    l.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[test]
fn the_footer_offers_another_machines_actions_only_while_it_is_live() {
    let mut app = with_nugget(0);
    select_nug(&mut app, "getaway");
    let f = footer_line(&app);
    for chip in [
        "⏎ attach",
        "x stop",
        "r restart",
        "n new",
        "c child",
        "R rename",
        "m move",
        "d delete",
        "C disconnect",
    ] {
        assert!(f.contains(chip), "{chip}: {f}");
    }
    select_nug(&mut app, "cold");
    let f = footer_line(&app);
    assert!(f.contains("⏎ start+attach") && f.contains("s start"), "{f}");
    // the connection goes: connect, its groups and the list's keys only
    ev(&mut app, HostEventKind::State(HostState::Lost));
    app.flash = None;
    select_nug(&mut app, "cold");
    let f = footer_line(&app);
    for chip in [
        "start", "R rename", "m move", "d delete", "n new", "c child",
    ] {
        assert!(!f.contains(chip), "{chip}: {f}");
    }
    assert!(f.contains("C connect"), "{f}");
    assert!(f.contains("/ filter"), "{f}");
}

#[test]
fn the_new_dialog_shows_its_machine_and_that_machines_tools() {
    let mut app = with_nugget(0);
    select_nug(&mut app, "getaway");
    key(&mut app, KeyCode::Char('n'));
    let rows = popup_rows(&draw(&app, 160, 40)).join("\n");
    assert!(rows.contains("Machine"), "{rows}");
    assert!(rows.contains("nugget"), "{rows}");
    assert!(rows.contains("codex"), "its default tool: {rows}");
    assert!(rows.contains("/work/getaway"), "its path as it is: {rows}");
    // ← this machine
    key(&mut app, KeyCode::BackTab);
    key(&mut app, KeyCode::Left);
    let rows = popup_rows(&draw(&app, 160, 40)).join("\n");
    assert!(rows.contains("local (this machine)"), "{rows}");
    // a child: its parent's machine, fixed
    key(&mut app, KeyCode::Esc);
    key(&mut app, KeyCode::Char('c'));
    let rows = popup_rows(&draw(&app, 160, 40)).join("\n");
    assert!(rows.contains("nugget (the parent's)"), "{rows}");
    // without other machines: no machine field
    let mut app = sample_app((160, 40));
    key(&mut app, KeyCode::Char('n'));
    let rows = popup_rows(&draw(&app, 160, 40)).join("\n");
    assert!(!rows.contains("Machine"), "{rows}");
    // any size: the frame keeps both corners, and the machine stays whole
    // in the title from 24 cells on (" New session on nugget " between
    // the corners)
    let mut app = with_nugget(0);
    select_nug(&mut app, "getaway");
    key(&mut app, KeyCode::Char('n'));
    for w in 0..90u16 {
        for h in [0u16, 1, 2, 3, 8, 20] {
            let Some(top) = popup_frame_top(&draw(&app, w, h)) else {
                assert!(w == 0 || h == 0, "{w}x{h}: no dialog");
                continue;
            };
            if w >= 2 {
                assert!(top.ends_with('┓'), "{w}x{h}: {top}");
            }
            if w >= 24 {
                assert!(top.starts_with("┏ New session on nugget"), "{w}x{h}: {top}");
            }
        }
    }
}

#[test]
fn the_recover_banner_says_where() {
    let mut app = with_nugget(2);
    // only another machine's
    assert_eq!(
        recover_banner(&app).as_deref(),
        Some("⚠ 2 sessions to recover (2 on nugget) — press v to recover")
    );
    app.local.recover = RecoverSummary {
        count: 1,
        after_server_exit: true,
    };
    let b = recover_banner(&app).unwrap();
    assert_eq!(
        b,
        "⚠ 3 sessions to recover (1 here, 2 on nugget) — press v to recover"
    );
    let s = screen(&draw(&app, 160, 40));
    assert!(s.contains("(1 here, 2 on nugget)"), "{s}");
    // narrow: the short form counts every machine
    let s = screen(&draw(&app, 60, 20));
    assert!(s.contains("⚠ 3 to recover"), "{s}");
    // that machine not connected: only this one's, worded as always
    ev(&mut app, HostEventKind::State(HostState::NotConnected));
    let b = recover_banner(&app).unwrap();
    assert!(b.starts_with("⚠ 1 session was running before"), "{b}");
    assert!(!b.contains("nugget"), "{b}");
}

/// The top border of the dialog shown.
fn popup_top(buf: &Buffer) -> String {
    text(buf)
        .into_iter()
        .find(|l| l.contains('┏'))
        .expect("a popup")
}

/// Review E4a: a long session title is shortened in the rename and move
/// dialogs' titles, never the machine's name.
#[test]
fn a_long_title_never_cuts_the_machine_out_of_a_prompts_title() {
    let long = "a-very-long-session-title-that-goes-on-and-on-xyz";
    assert_eq!(long.chars().count(), 49);
    let long = format!("{long}!");
    for open in ['R', 'm'] {
        let mut app = with_nugget(0);
        select_nug(&mut app, "getaway");
        key(&mut app, KeyCode::Char(open));
        match &mut app.mode {
            crate::tui::app::Mode::Dialog(
                crate::tui::app::Dialog::Rename(p) | crate::tui::app::Dialog::Move(p),
            ) => p.session_title.clone_from(&long),
            m => panic!("{open}: no prompt: {m:?}"),
        }
        let top = popup_top(&draw(&app, 100, 30));
        assert!(top.contains("' on nugget"), "{open}: {top}");
        assert!(top.contains("'a-very-long"), "{open}: {top}");
        // narrow: the machine is kept as long as it fits ("'…' on nugget",
        // 13 cells, from 19 wide on), the dialog's words before the
        // session's; two cells of the border stay after the title, and
        // both corners
        let top = popup_top(&draw(&app, 30, 12));
        assert!(top.contains("on nugget"), "{open}: {top}");
        for w in 2..90u16 {
            for h in [3u16, 8] {
                let top = popup_frame_top(&draw(&app, w, h)).expect("a popup");
                assert!(top.starts_with('┏') && top.ends_with('┓'), "{w}x{h}: {top}");
                if w >= 6 {
                    assert!(leaves_two_border_cells(&top), "{w}x{h}: {top}");
                }
                if w >= 19 {
                    assert!(top.contains("…' on nugget ━━"), "{w}x{h}: {top}");
                }
                // the dialog's words whole from where they fit with the
                // shortest tail
                let (words, from) = if open == 'R' {
                    ("Rename '", 26)
                } else {
                    ("Move to group '", 33)
                };
                if w >= from {
                    assert!(top.starts_with(&format!("┏ {words}")), "{w}x{h}: {top}");
                }
            }
        }
    }
    // this machine's: as before
    let mut app = with_nugget(0);
    app.selected = app
        .rows
        .iter()
        .position(|r| matches!(r, Row::Session { host, .. } if host.is_local()))
        .unwrap();
    key(&mut app, KeyCode::Char('R'));
    let top = popup_top(&draw(&app, 100, 30));
    assert!(top.contains("Rename '") && !top.contains(" on "), "{top}");
}

/// Review finding 1: a prompt of this machine's session draws its title as
/// the last commit did, the whole "Rename '<title>'" cut at its end (the
/// closing quote goes first), cell for cell.
#[test]
fn a_local_prompts_long_title_is_cut_at_its_end_as_before() {
    let mut app = sample_app((50, 14));
    key(&mut app, KeyCode::Char('R'));
    let top = popup_top(&draw(&app, 50, 14));
    assert!(top.contains("本… ━"), "{top}");
    assert!(!top.contains("…'"), "{top}");
    assert_eq!(top, "┏ Rename '日本語のタイトルはとても長いです本… ━━━┓");
}

/// Review finding 2: the title of a prompt is built for the room it gets:
/// never wider, this machine's as the last commit cut it, another
/// machine's with the machine whole from the room for "'…' on nugget"
/// on, and with the dialog's words whole from the room for them and that.
#[test]
fn a_prompts_title_never_outgrows_its_room_and_keeps_the_machine_while_it_fits() {
    let nugget = HostId::Remote("nugget".into());
    let sessions = [
        "a-very-long-session-title-that-goes-on-and-on-xyz!".to_string(),
        "日本語のタイトルはとても長いです本当に長い".to_string(),
        String::new(),
        "x".to_string(),
        "e\u{301}".repeat(40),
        "שלום עולם ".repeat(6),
        "x".repeat(32),
    ];
    let shortest_tail = width("'…' on nugget");
    for title in ["Rename", "Move to group", "Rename group", ""] {
        for session in &sessions {
            for max in 0..90usize {
                let here = prompt_title(title, session, &HostId::Local, max);
                assert!(width(&here) <= max, "{max} {title} {session}: {here}");
                assert_eq!(
                    here,
                    truncate(&format!("{title} '{session}'"), max),
                    "{max}: this machine's is cut at its end, as before"
                );
                let there = prompt_title(title, session, &nugget, max);
                assert!(width(&there) <= max, "{max} {title} {session}: {there}");
                if max >= shortest_tail {
                    assert!(there.ends_with("' on nugget"), "{max} {title}: {there}");
                    assert!(there.contains('\''), "{max}: {there}");
                }
                if !title.is_empty() && max > width(title) + shortest_tail {
                    assert!(
                        there.starts_with(&format!("{title} '")),
                        "{max} {title}: {there}"
                    );
                }
                // with room for all of it, all of it
                let full = format!("{title} '{session}' on nugget");
                let full = full.trim_start();
                if max >= width(full) {
                    assert_eq!(there, full);
                }
            }
        }
    }
}

/// The new-child dialog of another machine's session shortens the
/// parent's title, never the machine: " on nugget" stays whole with the
/// border's two cells after it, at any width the parent's title has room
/// in; this machine's child dialog is as before.
#[test]
fn a_long_parent_title_never_cuts_the_machine_out_of_the_new_child_dialog() {
    let long = "a-very-long-parent-title-that-goes-on-and-on-and-on-and-on-xyz";
    let mut app = with_nugget(0);
    select_nug(&mut app, "getaway");
    key(&mut app, KeyCode::Char('c'));
    match &mut app.mode {
        crate::tui::app::Mode::Dialog(crate::tui::app::Dialog::New(form)) => {
            form.parent.as_mut().expect("a child dialog").1 = long.to_string();
        }
        m => panic!("no new-child dialog: {m:?}"),
    }
    for w in [40u16, 60, 78, 100, 160] {
        let top = popup_frame_top(&draw(&app, w, 30)).expect("a popup");
        assert!(top.contains("…' on nugget "), "{w}: {top}");
        assert!(leaves_two_border_cells(&top), "{w}: {top}");
        assert!(top.starts_with("┏ New child of 'a-v"), "{w}: {top}");
    }
    // this machine's: the parent's title cut to the room the last commit
    // gave it (the dialog's width less 26)
    let mut app = sample_app((100, 30));
    app.selected = app
        .rows
        .iter()
        .position(|r| matches!(r, Row::Session { .. }))
        .unwrap();
    key(&mut app, KeyCode::Char('c'));
    match &mut app.mode {
        crate::tui::app::Mode::Dialog(crate::tui::app::Dialog::New(form)) => {
            form.parent.as_mut().expect("a child dialog").1 = long.to_string();
        }
        m => panic!("no new-child dialog: {m:?}"),
    }
    let top = popup_frame_top(&draw(&app, 100, 30)).expect("a popup");
    let want = format!("New child of '{}'", truncate(long, 78 - 26));
    assert!(top.starts_with(&format!("┏ {want} ━")), "{top}");
    assert!(!top.contains(" on "), "{top}");
}
