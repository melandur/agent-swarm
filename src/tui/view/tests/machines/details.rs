//! Machine-level screens in detail: a machine's preview fields in every
//! state and with each kind of problem, the invariants of a screen with
//! several machines at every size, names at their edges, text from
//! another machine with control characters, the group picker's edges, and
//! golden screens of the machine level.

use super::*;

/// The sample app with three other machines: `nugget` connected (groups
/// herald and infra chosen, three sessions), `uplink` lost (its rows from
/// before, dimmed) and `edge` that failed to connect.
fn fleet(size: (u16, u16)) -> App {
    let mut app = sample_app(size);
    let chosen = GroupSelection::Groups(vec!["herald".into(), "infra".into()]);
    app.add_remote("nugget", "me@nugget", chosen.clone(), None);
    ev(
        &mut app,
        "nugget",
        HostEventKind::State(HostState::Connected),
    );
    let s = vec![
        sess("n1", "getaway", Some("herald"), Status::Running),
        sess("n2", "cold", Some("herald"), Status::Stopped),
        sess("n3", "build", Some("infra"), Status::Waiting),
    ];
    let f = Fetched {
        snapshot: snap(&s, &[group("herald"), group("infra")]),
        groups: chosen,
        call: Duration::from_millis(30),
        rtt: Duration::from_millis(12),
        clock: None,
        received_ms: WALL0,
    };
    ev(&mut app, "nugget", HostEventKind::Snapshot(Box::new(f)));
    app.add_remote("uplink", "uplink", GroupSelection::All, None);
    ev(
        &mut app,
        "uplink",
        HostEventKind::Cached(Box::new(Cached {
            snapshot: snap(
                &[sess("u1", "simulation", Some("hpc"), Status::Running)],
                &[group("hpc")],
            ),
            saved_ms: WALL0 - 240_000,
            age: Duration::from_secs(240),
            clock: None,
        })),
    );
    ev(&mut app, "uplink", HostEventKind::State(HostState::Lost));
    app.add_remote("edge", "edge", GroupSelection::Nothing, None);
    ev(
        &mut app,
        "edge",
        HostEventKind::State(failed(Problem::Unreachable, false)),
    );
    app.mode = crate::tui::app::Mode::Normal;
    app.flash = None;
    app.update(Msg::Tick, now());
    app
}

/// The list's part of each screen line (left of the preview's border).
fn list_part(l: &str) -> String {
    l.split('│').next().unwrap_or("").to_string()
}

/// The first `cells` cells of a screen line (wide characters take two).
fn first_cells(l: &str, cells: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for c in l.chars() {
        let w = width(&c.to_string());
        if used + w > cells {
            break;
        }
        used += w;
        out.push(c);
    }
    out
}

/// The column (in cells) where the last character of `l` that is not a
/// space ends.
fn end_col(l: &str) -> usize {
    width(l.trim_end())
}

#[test]
fn a_machine_rows_counts_end_in_the_column_of_every_other_rows_counts() {
    for (w, h) in [(120u16, 40u16), (60, 30), (44, 30)] {
        let mut app = fleet((w, h));
        app.update(Msg::Resize(w, h), now());
        let lines = text(&draw(&app, w, h));
        // rows ending in a count ("● 1"): this machine's row, group
        // headers, nugget's row
        let ends: Vec<(usize, String)> = lines
            .iter()
            .map(|l| list_part(l))
            .filter(|l| {
                let t = l.trim();
                (t.starts_with('▾') || t.starts_with('▸'))
                    && t.ends_with(|c: char| c.is_ascii_digit())
                    && !t.ends_with(')')
            })
            .map(|l| (end_col(&l), l))
            .collect();
        assert!(
            ends.iter().any(|(_, l)| l.contains("nugget")),
            "{w}x{h}: {ends:#?}"
        );
        assert!(ends.iter().any(|(_, l)| l.contains("local")), "{w}x{h}");
        let first = ends[0].0;
        for (col, l) in &ends {
            assert_eq!(*col, first, "{w}x{h}: {l:?}\n{ends:#?}");
        }
    }
}

/// Select machine `name`'s own row.
fn select_host(app: &mut App, name: &str) {
    app.selected = app
        .rows
        .iter()
        .position(|r| matches!(r, Row::Host { host, .. } if *host == HostId::remote(name)))
        .unwrap_or_else(|| panic!("no row of {name}"));
    app.update(Msg::Tick, now());
}

/// Machine `name` of [hosts] with groups `chosen`, connected, its answer
/// `sn` applied.
fn connected_with(app: &mut App, name: &str, chosen: GroupSelection, sn: Snapshot) {
    app.add_remote(name, name, chosen.clone(), None);
    ev(app, name, HostEventKind::State(HostState::Connected));
    let f = Fetched {
        snapshot: sn,
        groups: chosen,
        call: Duration::from_millis(30),
        rtt: Duration::from_millis(12),
        clock: None,
        received_ms: WALL0,
    };
    ev(app, name, HostEventKind::Snapshot(Box::new(f)));
    app.mode = crate::tui::app::Mode::Normal;
    app.flash = None;
}

/// The preview's lines (right of the list's border), one space between
/// words.
fn preview_words(buf: &Buffer) -> String {
    text(buf)
        .iter()
        .filter_map(|l| l.split_once('│').map(|(_, r)| r.to_string()))
        .map(|r| r.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The preview's last line of field `label` (a machine's own fields are
/// in the body, below the header's "State expanded").
fn field_line(p: &str, label: &str) -> Option<String> {
    p.lines()
        .rev()
        .find(|l| l.starts_with(&format!("{label} ")))
        .map(str::to_string)
}

/// The list's part of machine `name`'s row (the preview's title, which
/// may name it too, is not searched).
fn list_row(buf: &Buffer, name: &str) -> String {
    text(buf)
        .iter()
        .map(|l| list_part(l))
        .find(|l| {
            let t = l.trim_start();
            t.starts_with(&format!("▾ {name} ")) || t.starts_with(&format!("▸ {name} "))
        })
        .unwrap_or_else(|| panic!("no row of {name}:\n{}", screen(buf)))
}

#[test]
fn a_machines_preview_names_each_problem_and_its_fix() {
    let reason = "ssh: connect to host nugget port 22: No route to host";
    for (state, words) in states() {
        let mut app = sample_app((220, 40));
        with_machine(&mut app, "nugget", state.clone());
        select_host(&mut app, "nugget");
        let p = preview_words(&draw(&app, 220, 40));
        let st = field_line(&p, "State").unwrap_or_else(|| panic!("{state:?}: {p}"));
        // the long form, hint and all
        assert!(
            st.contains(&words.split_whitespace().collect::<Vec<_>>().join(" ")),
            "{state:?}: {st}"
        );
        assert_eq!(field_line(&p, "SSH").as_deref(), Some("SSH nugget"), "{p}");
        let fix = field_line(&p, "Fix");
        match &state {
            HostState::Failed(f) => {
                let r = field_line(&p, "Reason").unwrap_or_else(|| panic!("{state:?}: {p}"));
                assert!(r.contains(reason), "{state:?}: {r}");
                let want = match f.problem {
                    Problem::LoginFailed | Problem::UnknownHostKey => Some(
                        "Fix run `agent-swarm host connect nugget` in a terminal (it may ask you to type)",
                    ),
                    Problem::AgentSwarmMissing | Problem::NeedsUpdate => {
                        Some("Fix agent-swarm host install nugget")
                    }
                    _ => None,
                };
                assert_eq!(fix.as_deref(), want, "{state:?}: {p}");
            }
            _ => {
                assert_eq!(field_line(&p, "Reason"), None, "{state:?}: {p}");
                assert_eq!(fix, None, "{state:?}: {p}");
            }
        }
        // the round trip only while connected
        assert_eq!(
            field_line(&p, "Round trip").is_some(),
            state == HostState::Connected,
            "{state:?}: {p}"
        );
        assert!(field_line(&p, "Problem").is_none(), "{state:?}: {p}");
    }
    // narrower: a long reason and fix wrap, every word kept
    let mut app = sample_app((100, 40));
    with_machine(&mut app, "nugget", failed(Problem::LoginFailed, false));
    select_host(&mut app, "nugget");
    let p = preview_words(&draw(&app, 100, 40)).replace('\n', " ");
    assert!(
        p.contains("Reason ssh: connect to host nugget port 22: No route to host (a long reason that goes on)"),
        "{p}"
    );
    assert!(
        p.contains(
            "Fix run `agent-swarm host connect nugget` in a terminal (it may ask you to type)"
        ),
        "{p}"
    );
}

#[test]
fn a_live_connections_problems_show_on_its_row_and_in_its_preview() {
    let mut app = sample_app((160, 40));
    with_machine(&mut app, "nugget", HostState::Connected);
    select_host(&mut app, "nugget");
    let l = list_row(&draw(&app, 160, 40), "nugget");
    assert!(!l.contains("failed"), "{l}");
    // one fetch failed: the row counts it, the preview says what
    ev(
        &mut app,
        "nugget",
        HostEventKind::FetchFailed {
            error: "timed out after 30 s".into(),
            consecutive: 1,
        },
    );
    let buf = draw(&app, 160, 40);
    let l = list_row(&buf, "nugget");
    assert!(l.contains("connected · 12 ms · ⚠ 1 failed"), "{l}");
    let p = preview_words(&buf);
    assert_eq!(
        field_line(&p, "Problem").as_deref(),
        Some("Problem the last update failed: timed out after 30 s"),
        "{p}"
    );
    // three in a row
    ev(
        &mut app,
        "nugget",
        HostEventKind::FetchFailed {
            error: "timed out after 30 s".into(),
            consecutive: 3,
        },
    );
    let buf = draw(&app, 160, 40);
    assert!(list_row(&buf, "nugget").contains("⚠ 3 failed"));
    let p = preview_words(&buf);
    assert!(
        p.contains("Problem the last 3 updates failed: timed out after 30 s"),
        "{p}"
    );
    // a disconnect that failed: a second problem line
    ev(
        &mut app,
        "nugget",
        HostEventKind::DisconnectFailed("ssh -O exit: no such process".into()),
    );
    let p = preview_words(&draw(&app, 160, 40));
    assert!(
        p.contains("Problem disconnecting failed: ssh -O exit: no such process"),
        "{p}"
    );
    assert!(p.contains("the last 3 updates failed"), "{p}");
    // its worker ended: the row says only that, the preview why and what
    // to do
    ev(&mut app, "nugget", HostEventKind::WorkerDied("boom".into()));
    let buf = draw(&app, 160, 40);
    let l = list_row(&buf, "nugget");
    assert!(l.contains("nugget  ⚠ not watched"), "{l}");
    assert!(!l.contains("connected"), "{l}");
    let p = preview_words(&buf);
    assert!(
        p.contains("Problem its worker ended (boom); restart agent-swarm to watch it again"),
        "{p}"
    );
    assert!(
        field_line(&p, "State").is_some_and(|s| s.contains("⚠ not watched")),
        "{p}"
    );
}

#[test]
fn a_machines_preview_shows_its_status_and_tmux_errors_there() {
    let mut app = sample_app((160, 40));
    let s = vec![sess("n1", "getaway", Some("herald"), Status::Running)];
    let mut sn = snap(&s, &[group("herald")]);
    sn.tmux_error = Some("tmux: no server running on /tmp/tmux-1000/x".into());
    connected_with(
        &mut app,
        "nugget",
        GroupSelection::Groups(vec!["herald".into()]),
        sn,
    );
    select_host(&mut app, "nugget");
    let p = preview_words(&draw(&app, 160, 40));
    assert_eq!(
        field_line(&p, "Its tmux").as_deref(),
        Some("Its tmux tmux: no server running on /tmp/tmux-1000/x"),
        "{p}"
    );
    assert!(field_line(&p, "Its status").is_none(), "{p}");
    // a pass that failed there
    let mut sn = snap(&s, &[group("herald")]);
    sn.error = Some("database is locked".into());
    let f = Fetched {
        snapshot: sn,
        groups: GroupSelection::Groups(vec!["herald".into()]),
        call: Duration::ZERO,
        rtt: Duration::from_millis(12),
        clock: None,
        received_ms: WALL0,
    };
    ev(&mut app, "nugget", HostEventKind::Snapshot(Box::new(f)));
    let p = preview_words(&draw(&app, 160, 40));
    assert_eq!(
        field_line(&p, "Its status").as_deref(),
        Some("Its status database is locked"),
        "{p}"
    );
    // (its sessions stay as they were)
    assert!(p.contains("getaway"), "{p}");
}

#[test]
fn a_machines_groups_field_says_what_is_chosen_in_every_case() {
    let s = vec![sess("n1", "getaway", Some("herald"), Status::Running)];
    // snap(): herald and "other" there
    let list = |names: &[&str]| GroupSelection::Groups(names.iter().map(|n| (*n).into()).collect());
    // (chosen, whether that machine's groups are known, the Groups field,
    // the Missing field)
    let cases: Vec<(GroupSelection, bool, &str, Option<&str>)> = vec![
        (GroupSelection::Nothing, true, "none chosen yet", None),
        (
            GroupSelection::All,
            true,
            "all 2 groups, also new ones",
            None,
        ),
        (
            GroupSelection::All,
            false,
            "all groups, also new ones",
            None,
        ),
        (list(&["herald"]), true, "1 of 2 groups", None),
        (
            list(&["herald", "gone"]),
            true,
            "1 of 2 groups",
            Some("Missing not there: gone"),
        ),
        // a machine without any group: every chosen one is not there
        (
            list(&["herald", "gone"]),
            false,
            "2 chosen",
            Some("Missing not there: herald, gone"),
        ),
        // the sessions without a group, chosen while that machine has
        // none: they count as a group that is there and are never missing
        (list(&["", "herald"]), true, "2 of 3 groups", None),
        // no group known there: no count is claimed, with or without them
        (list(&[""]), false, "1 chosen", None),
        (
            list(&["", "herald"]),
            false,
            "2 chosen",
            Some("Missing not there: herald"),
        ),
    ];
    for (chosen, known, words, missing) in cases {
        let mut app = sample_app((160, 40));
        let mut sn = snap(&s, &[group("herald")]);
        if !known {
            sn.all_groups.clear();
        }
        connected_with(&mut app, "nugget", chosen.clone(), sn);
        select_host(&mut app, "nugget");
        let p = preview_words(&draw(&app, 160, 40));
        assert_eq!(
            field_line(&p, "Groups").as_deref(),
            Some(format!("Groups {words}").as_str()),
            "{chosen:?} {known}: {p}"
        );
        assert_eq!(
            field_line(&p, "Missing").as_deref(),
            missing,
            "{chosen:?} {known}: {p}"
        );
    }
    // never in contact: what is chosen, nothing said missing (nothing is
    // known there)
    let mut app = sample_app((160, 40));
    with_machine(&mut app, "nugget", HostState::NotConnected);
    select_host(&mut app, "nugget");
    let p = preview_words(&draw(&app, 160, 40));
    assert_eq!(
        field_line(&p, "Groups").as_deref(),
        Some("Groups 1 chosen"),
        "{p}"
    );
    assert_eq!(field_line(&p, "Missing"), None, "{p}");
    // ... also with the sessions without a group among them
    let mut app = sample_app((160, 40));
    app.add_remote("nugget", "nugget", list(&["", "herald"]), None);
    ev(
        &mut app,
        "nugget",
        HostEventKind::State(HostState::NotConnected),
    );
    select_host(&mut app, "nugget");
    let p = preview_words(&draw(&app, 160, 40));
    assert_eq!(
        field_line(&p, "Groups").as_deref(),
        Some("Groups 2 chosen"),
        "{p}"
    );
    assert_eq!(field_line(&p, "Missing"), None, "{p}");
}

#[test]
fn a_cached_machines_preview_says_its_rows_are_from_before_and_not_counted() {
    let mut app = fleet((160, 40));
    select_host(&mut app, "uplink");
    let buf = draw(&app, 160, 40);
    let p = preview_words(&buf);
    assert_eq!(
        field_line(&p, "Shown").as_deref(),
        Some("Shown as of 4m ago: what was known before, not counted"),
        "{p}"
    );
    assert!(
        field_line(&p, "State").is_some_and(|s| s.contains("⚠ connection lost")),
        "{p}"
    );
    // (the preview's state is the long one without the age: that is on
    // the Shown line)
    assert!(
        !field_line(&p, "State")
            .unwrap_or_default()
            .contains("as of"),
        "{p}"
    );
    // its session is listed in the preview, dimmed in the list
    assert!(p.contains("simulation"), "{p}");
    // a connected one has no such line
    select_host(&mut app, "nugget");
    let p = preview_words(&draw(&app, 160, 40));
    assert_eq!(field_line(&p, "Shown"), None, "{p}");
}

/// What a list row shows first: a machine's name, a group's, a session's
/// title.
fn row_label(app: &App, r: &Row) -> String {
    match r {
        Row::Host { host, .. } => host.label().to_string(),
        Row::Group { name, .. } => name.clone().unwrap_or_else(|| "(ungrouped)".into()),
        Row::Session { .. } => app
            .row_session(r)
            .map(|s| s.title.clone())
            .unwrap_or_default(),
    }
}

/// The rows of the list (screen rows of `list_inner`) whose last cell is
/// in the selection bar.
fn bar_rows(app: &App, buf: &Buffer) -> Vec<u16> {
    let a = app.areas().list_inner;
    let bar = crate::tui::theme::in_bar(ratatui::style::Style::default());
    if a.width == 0 {
        return Vec::new();
    }
    let x = a.x + a.width - 1;
    (a.y..a.y + a.height)
        .filter(|y| {
            let c = &buf[(x, *y)];
            Some(c.bg) == bar.bg.or(Some(ratatui::style::Color::Reset))
                && c.modifier.contains(bar.add_modifier)
                && !bar.add_modifier.is_empty()
        })
        .collect()
}

/// A screen with several machines, at every size from the smallest that
/// draws a list to a wide one, with every row selected in turn: each
/// machine's row holds its name (and its state where there is room for
/// it), no row is drawn twice, the selected row and only it is in the
/// selection bar, and the footer offers `C` and `p` only on another
/// machine's rows.
#[test]
fn a_screen_with_machines_keeps_its_rows_whole_at_every_size_and_selection() {
    let sizes: Vec<(u16, u16)> = (16..=160u16)
        .step_by(4)
        .flat_map(|w| [(w, 8u16), (w, 30)])
        .collect();
    let base = fleet((120, 40));
    let n = base.rows.len();
    for i in 0..n {
        let mut app = fleet((120, 40));
        app.selected = i;
        app.update(Msg::Tick, now());
        let selected = row_label(&app, &app.rows[i]);
        let remote = !app.rows[i].host().is_local();
        // the footer, wide enough for every chip
        app.update(Msg::Resize(240, 40), now());
        let footer = text(&draw(&app, 240, 40))
            .last()
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        // which machine, and whether this is its own row
        let host = app.rows[i].host().clone();
        let own = matches!(app.rows[i], Row::Host { .. });
        let has = |chip: &str| footer.contains(chip);
        match host.label() {
            "local" => {
                assert!(
                    !has(" C ") && !has("C connect") && !has("C disconnect"),
                    "{footer}"
                );
                assert!(!has("p groups"), "{selected}: {footer}");
            }
            // connected: disconnect, and its groups
            "nugget" => {
                assert!(
                    has("C disconnect") && has("p groups"),
                    "{selected}: {footer}"
                );
            }
            // lost, its groups known from before: connect (Enter on its
            // own row), and its groups
            "uplink" => {
                let connect = if own { "⏎ connect" } else { "C connect" };
                assert!(has(connect) && has("p groups"), "{selected}: {footer}");
                assert!(!has("disconnect"), "{selected}: {footer}");
            }
            // never answered: Enter connects, nothing to pick groups from
            "edge" => {
                assert!(has("⏎ connect") && !has("p groups"), "{selected}: {footer}");
                assert!(
                    !has("C connect") && !has("disconnect"),
                    "{selected}: {footer}"
                );
            }
            other => panic!("{other}"),
        }
        assert!(remote != host.is_local());
        for &(w, h) in &sizes {
            app.update(Msg::Resize(w, h), now());
            let buf = draw(&app, w, h);
            let lines = text(&buf);
            let a = app.areas().list_inner;
            if a.height == 0 || a.width == 0 {
                continue;
            }
            let list: Vec<String> = (a.y..a.y + a.height)
                .map(|y| first_cells(&lines[usize::from(y)], usize::from(a.width)))
                .collect();
            // the selected row, and only it, is in the bar, and it is the
            // row of the selection
            let bars = bar_rows(&app, &buf);
            assert_eq!(bars.len(), 1, "{w}x{h} {selected}:\n{}", screen(&buf));
            let row = &lines[usize::from(bars[0])];
            let shown = truncate(&selected, 3);
            let shown = shown.trim_end_matches('…');
            assert!(row.contains(shown), "{w}x{h} {selected}: {row}");
            // machine rows: the name whole where the row has room for it,
            // and the state's first word where there is room for both
            for name in ["nugget", "uplink", "edge"] {
                // (a machine's row starts at the list's edge)
                let Some(l) = list
                    .iter()
                    .find(|l| l.starts_with(&format!(" ▾ {}", &name[..2])))
                else {
                    continue;
                };
                if usize::from(a.width) >= 4 + name.len() {
                    assert!(l.contains(&format!("▾ {name}")), "{w}x{h}: {l}");
                }
                let first = if name == "nugget" { "connected" } else { "⚠" };
                if usize::from(a.width) >= 4 + name.len() + 2 + 20 {
                    assert!(l.contains(&format!("{name}  {first}")), "{w}x{h}: {l}");
                }
            }
            // no row twice (every row here differs from every other)
            if a.width >= 30 {
                let mut seen = std::collections::HashSet::new();
                for l in list.iter().filter(|l| !l.trim().is_empty()) {
                    assert!(
                        seen.insert(l.trim_end()),
                        "{w}x{h}: twice: {l}\n{}",
                        screen(&buf)
                    );
                }
            }
        }
    }
}

/// Text with escape sequences and control characters, as a machine could
/// send it: a CSI that clears the screen, an OSC that sets the window
/// title, a bell, carriage return, tab, backspace and a C1 CSI.
const EVIL: &str = "ok\u{1b}[2J\u{1b}]0;pwned\u{7}\r\t\u{8}\u{9b}31mend";

/// No cell of `buf` holds a control character (an escape sequence that
/// reached a cell would be sent to the terminal as it is).
fn assert_no_control_in_cells(buf: &Buffer, what: &str) {
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            let sym = buf[(x, y)].symbol();
            assert!(
                !sym.chars().any(char::is_control),
                "{what}: a control character at {x},{y}: {sym:?}\n{}",
                screen(buf)
            );
        }
    }
}

/// nugget connected, every text it sends holding [`EVIL`]: a session's
/// title and detail, a group's name, its version, host name, the errors of
/// its status pass and tmux, a failed fetch and disconnect, a chosen group
/// that is not there; the evil session selected.
fn evil_nugget(size: (u16, u16)) -> App {
    let mut app = sample_app(size);
    let group_name = format!("grp{EVIL}");
    let mut s = sess(
        "n1",
        &format!("title{EVIL}"),
        Some(&group_name),
        Status::Waiting,
    );
    s.status_detail = Some(format!("detail{EVIL}"));
    let mut sn = snap(&[s], &[group(&group_name)]);
    sn.version = format!("9.9{EVIL}");
    sn.host.hostname = format!("host{EVIL}");
    sn.tmux_error = Some(format!("tmux{EVIL}"));
    connected_with(
        &mut app,
        "nugget",
        GroupSelection::Groups(vec![group_name, format!("gone{EVIL}")]),
        sn,
    );
    ev(
        &mut app,
        "nugget",
        HostEventKind::FetchFailed {
            error: format!("fetch{EVIL}"),
            consecutive: 2,
        },
    );
    ev(
        &mut app,
        "nugget",
        HostEventKind::DisconnectFailed(format!("disconnect{EVIL}")),
    );
    app.selected = app
        .rows
        .iter()
        .position(|r| matches!(r, Row::Session { host, .. } if !host.is_local()))
        .unwrap();
    app.update(Msg::Tick, now());
    app
}

#[test]
fn escape_sequences_from_another_machine_never_reach_a_cell() {
    let sizes = [(160u16, 40u16), (100, 30), (60, 20), (30, 10)];
    for (w, h) in sizes {
        // the list, the session's preview (title, detail, its capture)
        let mut app = evil_nugget((w, h));
        let buf = draw(&app, w, h);
        assert_no_control_in_cells(&buf, &format!("{w}x{h} list"));
        if w >= 100 {
            let s = screen(&buf);
            // (the visible rest of the text is drawn: the places are used)
            assert!(s.contains("titleok"), "{s}");
            assert!(s.contains("grpok"), "{s}");
        }
        for result in [
            Ok(crate::tui::ansi::parse(&format!(
                "line{EVIL}\nsecond{EVIL}"
            ))),
            Err(crate::tui::app::PreviewError::Failed(format!(
                "capture{EVIL}"
            ))),
        ] {
            app.update(
                Msg::preview(
                    HostId::remote("nugget"),
                    PreviewUpdate {
                        id: "n1".into(),
                        result,
                        activity: 0,
                        captured_at_ms: WALL0,
                        lines: 20,
                        recorded: false,
                    },
                ),
                now(),
            );
            assert_no_control_in_cells(&draw(&app, w, h), &format!("{w}x{h} preview"));
        }
        // the capture kept once the connection is lost (drawn dimmed)
        ev(&mut app, "nugget", HostEventKind::State(HostState::Lost));
        assert_no_control_in_cells(&draw(&app, w, h), &format!("{w}x{h} kept"));
        // the machine's row and its details (version, host name, errors,
        // missing group)
        let mut app = evil_nugget((w, h));
        select_host(&mut app, "nugget");
        let buf = draw(&app, w, h);
        assert_no_control_in_cells(&buf, &format!("{w}x{h} details"));
        if w >= 160 {
            let p = preview_words(&buf);
            for word in [
                "9.9ok",
                "hostok",
                "tmuxok",
                "fetchok",
                "disconnectok",
                "goneok",
            ] {
                assert!(p.contains(word), "{word}: {p}");
            }
        }
        // its failure's reason
        ev(
            &mut app,
            "nugget",
            HostEventKind::State(HostState::Failed(crate::core::hosts::Failure {
                problem: Problem::Error,
                detail: format!("reason{EVIL}"),
                connection_open: true,
            })),
        );
        assert_no_control_in_cells(&draw(&app, w, h), &format!("{w}x{h} failure"));
        // the status line
        let mut app = evil_nugget((w, h));
        app.flash = Some(crate::tui::app::Flash {
            text: format!("'title{EVIL}' on nugget started; Enter attaches"),
            level: crate::tui::app::Level::Info,
            until: now().mono + Duration::from_secs(60),
        });
        assert_no_control_in_cells(&draw(&app, w, h), &format!("{w}x{h} status line"));
        // the dialogs that show its title or its groups' names
        for open in ['R', 'm', 'd', 'c', 'p'] {
            let mut app = evil_nugget((w, h));
            key(&mut app, KeyCode::Char(open));
            assert!(
                matches!(app.mode, crate::tui::app::Mode::Dialog(_)),
                "{open}: no dialog"
            );
            assert_no_control_in_cells(&draw(&app, w, h), &format!("{w}x{h} dialog {open}"));
        }
        // the rename of its group
        let mut app = evil_nugget((w, h));
        app.selected = app
            .rows
            .iter()
            .position(|r| matches!(r, Row::Group { host, .. } if !host.is_local()))
            .unwrap();
        app.update(Msg::Tick, now());
        key(&mut app, KeyCode::Char('R'));
        assert!(matches!(app.mode, crate::tui::app::Mode::Dialog(_)));
        assert_no_control_in_cells(&draw(&app, w, h), &format!("{w}x{h} group rename"));
    }
}

/// Names at their edges: the shortest and longest machine names (one
/// character, 32), group names (none: the ungrouped sessions; wide;
/// right-to-left; 32 characters) and session titles (wide, combining,
/// right-to-left, 32 characters) are drawn whole where they fit and cut
/// with "…" where they do not, in rows and dialog titles.
#[test]
fn names_at_their_edges_are_whole_where_they_fit_and_cut_with_an_ellipsis() {
    let long_host = "a234567890123456789012345678901_";
    assert_eq!(long_host.len(), 32);
    let long = "s234567890123456789012345678901z";
    let titles = [
        "日本語のタイトル",
        "cafe\u{301}-e\u{301}e\u{301}e\u{301}",
        "שלום עולם",
        long,
    ];
    let groups = ["", "グループ", "קבוצה", "g234567890123456789012345678901z"];
    for name in ["x", long_host] {
        let mut app = sample_app((160, 40));
        let s: Vec<Session> = titles
            .iter()
            .zip(groups)
            .enumerate()
            .map(|(i, (t, g))| {
                sess(
                    &format!("n{i}"),
                    t,
                    (!g.is_empty()).then_some(g),
                    Status::Running,
                )
            })
            .collect();
        let gs: Vec<Group> = groups
            .iter()
            .filter(|g| !g.is_empty())
            .map(|g| group(g))
            .collect();
        connected_with(&mut app, name, GroupSelection::All, snap(&s, &gs));
        // (that machine's rows)
        let labels: Vec<String> = app
            .rows
            .iter()
            .filter(|r| !r.host().is_local())
            .map(|r| row_label(&app, r))
            .collect();
        assert_eq!(labels.len(), 1 + 4 + 4, "{labels:?}");
        for w in [160u16, 100, 60, 40, 24] {
            app.update(Msg::Resize(w, 40), now());
            let buf = draw(&app, w, 40);
            let lw = usize::from(app.areas().list_inner.width);
            let list: Vec<String> = text(&buf).iter().map(|l| first_cells(l, lw)).collect();
            for label in labels.iter().filter(|l| !l.is_empty()) {
                // (indent, tree, glyph, a tool or counts on the right)
                let whole = list.iter().any(|l| l.contains(label.as_str()));
                if lw >= 60 {
                    assert!(whole, "{w}: {label} not whole:\n{}", list.join("\n"));
                    continue;
                }
                // narrower: whole, or a start of it with "…"
                let cut = (1..width(label)).rev().any(|k| {
                    let t = truncate(label, k);
                    t.ends_with('…')
                        && t.chars().count() > 1
                        && list.iter().any(|l| l.contains(t.as_ref()))
                });
                assert!(
                    whole || cut || lw < 24,
                    "{w}: {label}:\n{}",
                    list.join("\n")
                );
            }
        }
        // the dialogs' titles: the session's title whole and the machine
        // where there is room; a session of another machine
        app.update(Msg::Resize(120, 30), now());
        for t in titles {
            let i = app
                .rows
                .iter()
                .position(|r| app.row_session(r).is_some_and(|s| s.title == t))
                .unwrap();
            app.selected = i;
            app.update(Msg::Tick, now());
            key(&mut app, KeyCode::Char('R'));
            let top = popup_frame_top(&draw(&app, 120, 30)).expect("a popup");
            // (the rename dialog is 66 wide: 60 cells for its title)
            let full = format!("Rename '{t}' on {name}");
            if width(&full) <= 60 {
                assert!(top.contains(&format!(" {full} ")), "{top}");
            } else {
                let first: String = t.chars().take(1).collect();
                assert!(top.contains(&format!("Rename '{first}")), "{top}");
                assert!(top.contains(&format!("…' on {name} ")), "{top}");
            }
            assert!(leaves_two_border_cells(&top), "{top}");
            key(&mut app, KeyCode::Esc);
        }
    }
}

/// nugget connected with nothing chosen yet and these groups there: its
/// picker opens by itself.
fn picker_with(groups: &[&str], size: (u16, u16)) -> App {
    let mut app = sample_app(size);
    let gs: Vec<Group> = groups.iter().map(|g| group(g)).collect();
    let mut sn = snap(&[], &gs);
    // (snap adds "other": only these here)
    sn.all_groups.retain(|g| g.name != "other");
    app.add_remote("nugget", "nugget", GroupSelection::Nothing, None);
    ev(
        &mut app,
        "nugget",
        HostEventKind::State(HostState::Connected),
    );
    let f = Fetched {
        snapshot: sn,
        groups: GroupSelection::Nothing,
        call: Duration::ZERO,
        rtt: Duration::ZERO,
        clock: None,
        received_ms: WALL0,
    };
    ev(&mut app, "nugget", HostEventKind::Snapshot(Box::new(f)));
    assert!(
        matches!(
            app.mode,
            crate::tui::app::Mode::Dialog(crate::tui::app::Dialog::Groups(_))
        ),
        "the picker opens by itself"
    );
    app
}

/// The picker's lines with a tick box.
fn picker_lines(buf: &Buffer) -> Vec<String> {
    popup_rows(buf)
        .into_iter()
        .filter(|l| l.contains("[ ]") || l.contains("[x]"))
        .collect()
}

#[test]
fn the_picker_lists_no_one_or_many_groups_and_keeps_the_selection_in_view() {
    // no groups there: only "all groups"
    let app = picker_with(&[], (100, 30));
    let buf = draw(&app, 100, 30);
    let lines = picker_lines(&buf);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].contains("▶ [ ] all groups, also new ones"),
        "{lines:?}"
    );
    assert!(
        popup_frame_top(&buf)
            .unwrap()
            .contains("Groups shown of nugget")
    );
    // one
    let app = picker_with(&["herald"], (100, 30));
    let lines = picker_lines(&draw(&app, 100, 30));
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(lines[1].trim_end().ends_with("[ ] herald  1"), "{lines:?}");
    // more than fit: the shown lines follow the selection, in order, the
    // selected one always among them
    let names: Vec<String> = (0..30).map(|i| format!("group-{i:02}")).collect();
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let mut app = picker_with(&refs, (100, 20));
    let all: Vec<String> = std::iter::once("all groups, also new ones".to_string())
        .chain(names.iter().cloned())
        .collect();
    for step in 0..all.len() + 3 {
        let lines = picker_lines(&draw(&app, 100, 20));
        assert!(
            lines.len() >= 3 && lines.len() < all.len(),
            "{step}: {lines:?}"
        );
        let sel: Vec<&String> = lines.iter().filter(|l| l.contains('▶')).collect();
        assert_eq!(sel.len(), 1, "{step}: {lines:?}");
        let want = &all[step.min(all.len() - 1)];
        assert!(sel[0].contains(want.as_str()), "{step}: {want}: {lines:?}");
        // consecutive lines of the list
        let first = all
            .iter()
            .position(|a| lines[0].contains(a.as_str()))
            .unwrap();
        for (k, l) in lines.iter().enumerate() {
            assert!(l.contains(all[first + k].as_str()), "{step}: {lines:?}");
        }
        key(&mut app, KeyCode::Down);
    }
    // the last one is shown at the bottom
    let lines = picker_lines(&draw(&app, 100, 20));
    assert!(lines.last().unwrap().contains("group-29"), "{lines:?}");
}

#[test]
fn a_very_long_group_name_is_cut_in_the_picker_and_its_count_kept() {
    let long = format!("{}-end", "very-long-group-name-".repeat(5));
    for w in [100u16, 60, 40] {
        let wide = "日本語のグループ名がとても長い場合でも".repeat(2);
        let app = picker_with(&[long.as_str(), wide.as_str()], (w, 30));
        let buf = draw(&app, w, 30);
        let lines = picker_lines(&buf);
        assert_eq!(lines.len(), 3, "{w}: {lines:?}");
        let l = lines[1].trim_end();
        assert!(l.contains("[ ] very-long-group-name-"), "{w}: {l}");
        assert!(l.contains('…') && !l.contains("-end"), "{w}: {l}");
        // the count stays after the cut name
        assert!(l.ends_with("…  1"), "{w}: {l}");
        let l = lines[2].trim_end();
        assert!(l.contains("[ ] 日本語") && l.ends_with("…  1"), "{w}: {l}");
        // the frame is whole
        assert!(popup_frame_top(&buf).unwrap().ends_with('┓'), "{w}");
    }
}

/// The picker that opened by itself has a line of introduction; where it
/// wraps, the dialog grows by its lines, so every group still shows when
/// the screen has the room.
#[test]
fn a_wrapped_introduction_never_hides_a_group_of_the_picker() {
    for w in 24..=100u16 {
        let app = picker_with(&["herald", "infra"], (w, 30));
        let buf = draw(&app, w, 30);
        let lines = picker_lines(&buf);
        assert_eq!(lines.len(), 3, "{w}:\n{}", screen(&buf));
        let rows = popup_rows(&buf).join("\n");
        assert!(rows.contains("Space tick"), "{w}: {rows}");
    }
}

/// The keybinding screen, scrolled at any height, with and without other
/// machines: the selected action is the one row marked, in view at every
/// step, and the machines' actions are listed (and reached) only with
/// machines.
#[test]
fn the_keys_screen_keeps_the_selected_action_in_view_with_and_without_machines() {
    for machines in [false, true] {
        for h in [12u16, 16, 24, 60] {
            let mut app = sample_app((100, h));
            if machines {
                app.add_remote("nugget", "nugget", GroupSelection::All, None);
            }
            key(&mut app, KeyCode::Char('?'));
            let mut labels = Vec::new();
            for step in 0..crate::tui::keys::ACTIONS.len() + 2 {
                let buf = draw(&app, 100, h);
                let rows = popup_rows(&buf);
                let marked: Vec<&String> = rows
                    .iter()
                    .filter(|l| l.trim_start().starts_with(crate::tui::theme::MARKER))
                    .collect();
                let crate::tui::app::Mode::Keys(v) = &app.mode else {
                    panic!("the keys screen closed");
                };
                let label = v.cmd().label();
                assert_eq!(marked.len(), 1, "{machines} {h} {step}: {rows:#?}");
                assert!(
                    marked[0].contains(label),
                    "{machines} {h} {step}: {label}: {rows:#?}"
                );
                labels.push(label);
                let all = rows.join("\n");
                if !machines {
                    assert!(!all.contains("Connect / disconnect machine"), "{h}: {all}");
                    assert!(!all.contains("Groups shown of a machine"), "{h}: {all}");
                }
                key(&mut app, KeyCode::Down);
            }
            assert_eq!(
                labels.contains(&"Connect / disconnect machine"),
                machines,
                "{machines} {h}: {labels:?}"
            );
            assert_eq!(
                labels.contains(&"Groups shown of a machine"),
                machines,
                "{machines} {h}: {labels:?}"
            );
        }
    }
}
