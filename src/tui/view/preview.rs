//! The preview: a title line and labelled fields about the selected
//! session (or group, or machine), then an "Output" rule and the live pane — or the
//! recorded last lines of a dead session, or why it is not running. Only
//! information: the keys for the selection are in the footer.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::Paragraph;

use super::{BADGES, Spans, ago, badges, pretty_detail, push_status, push_warning};
use crate::core::model::{Session, Status};
use crate::core::util::{format_age, short_id};
use crate::tui::app::{App, HostId, PreviewError, SessionKey};
use crate::tui::keys::Cmd;
use crate::tui::layout::PreviewAreas;
use crate::tui::rows::{Counts, Row, status_index};
use crate::tui::text::{fit, tilde, truncate, truncate_start, width};
use crate::tui::theme::{self, glyph, status_style};

pub(super) fn render(app: &App, f: &mut Frame<'_>, p: PreviewAreas) {
    match app.selected_row() {
        Some(row @ Row::Session { host, .. }) => {
            if let Some(s) = app.row_session(row) {
                render_session(app, f, p, host, s);
            }
        }
        Some(Row::Group {
            host,
            name,
            total,
            counts,
            collapsed,
        }) => render_group(
            app,
            f,
            p,
            host,
            Some(name.as_deref()),
            (*total, counts),
            *collapsed,
        ),
        Some(Row::Host {
            host,
            total,
            counts,
            collapsed,
        }) => render_group(app, f, p, host, None, (*total, counts), *collapsed),
        None => {
            let text = if app.local.loaded {
                "No session selected."
            } else {
                "loading…"
            };
            f.render_widget(Paragraph::new(Line::styled(text, theme::hint())), p.header);
        }
    }
}

/// How the header rows are used: a blank line after the title, and how
/// many field rows follow (a blank line closes a tall header).
fn plan(rows: u16) -> (bool, usize) {
    let rows = usize::from(rows);
    match rows {
        12.. => (true, rows - 3),
        4.. => (true, rows - 2),
        _ => (false, rows.saturating_sub(1)),
    }
}

/// A labelled field: label column, then the value.
struct Field {
    label: &'static str,
    value: Spans<'static>,
}

fn field(label: &'static str, value: Spans<'static>) -> Field {
    Field { label, value }
}

fn one(text: impl Into<String>, style: Style) -> Spans<'static> {
    let mut s = Spans::default();
    s.push(text.into(), style);
    s
}

fn none() -> Spans<'static> {
    one("–", theme::secondary())
}

fn dot(s: &mut Spans<'static>) {
    s.push(" · ", theme::muted());
}

/// Width of the label column (label and gap) for a header `w` wide.
fn label_width(w: usize) -> usize {
    if w >= 48 { 14 } else { 10 }
}

/// Title line, blank line, fields — as many as the header has rows for.
fn header_lines(title: Spans<'static>, fields: Vec<Field>, area: Rect) -> Vec<Line<'static>> {
    let w = usize::from(area.width);
    let (blank, n) = plan(area.height);
    let mut lines = Vec::with_capacity(n + 2);
    lines.push(title.clip(w).line());
    if blank {
        lines.push(Line::from(""));
    }
    let label_w = label_width(w);
    for f in fields.into_iter().take(n) {
        let mut s = Spans::default();
        s.push(fit(f.label, label_w - 1), theme::text());
        s.push(" ", theme::text());
        s.extend(f.value);
        lines.push(s.clip(w).line());
    }
    lines
}

/// The title line: `name` (truncated first), then `after` (the status),
/// and `chips` right-aligned when there is room for them.
fn title_line(
    name: &str,
    name_style: Style,
    after: Spans<'static>,
    chips: Spans<'static>,
    w: usize,
) -> Spans<'static> {
    let gap = if after.width > 0 { 2 } else { 0 };
    let fixed = gap + after.width;
    let with_chips = chips.width > 0 && w >= width(name).min(12) + fixed + 2 + chips.width;
    let name_w = w.saturating_sub(fixed + if with_chips { chips.width + 2 } else { 0 });
    let mut t = Spans::default();
    t.push(truncate(name, name_w).into_owned(), name_style);
    t.pad(gap);
    t.extend(after);
    if with_chips {
        t.pad(w.saturating_sub(t.width + chips.width));
        t.extend(chips);
    }
    t
}

fn chip(s: &mut Spans<'static>, text: &str, style: Style) {
    if s.width > 0 {
        s.push(" ", theme::text());
    }
    s.push(format!(" {text} "), style);
}

/// The "Output" rule (or another section name) with a note on the right.
fn rule(f: &mut Frame<'_>, area: Rect, name: &str, note: &str) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let w = usize::from(area.width);
    let mut s = Spans::default();
    s.push(name.to_string(), theme::text().add_modifier(Modifier::BOLD));
    s.push(" ", theme::text());
    let note_w = if note.is_empty() { 0 } else { width(note) + 2 };
    s.push(
        "─".repeat(w.saturating_sub(s.width + note_w)),
        theme::muted(),
    );
    if note_w > 0 {
        s.push(format!(" {note} "), theme::secondary());
    }
    f.render_widget(Paragraph::new(s.clip(w).line()), area);
}

// ----- session -----------------------------------------------------------------

fn render_session(app: &App, f: &mut Frame<'_>, p: PreviewAreas, host: &HostId, s: &Session) {
    let w = usize::from(p.header.width);
    let mut status = Spans::default();
    push_status(&mut status, s.status, theme::status_badge(s.status));
    let mut chips = Spans::default();
    chip(
        &mut chips,
        s.tool.as_str(),
        theme::tool_chip(s.tool.as_str()),
    );
    if let Some(g) = &s.group {
        chip(&mut chips, &truncate(g, 20), theme::group_chip());
    }
    let title = title_line(&s.title, theme::heading(), status, chips, w);
    let lines = header_lines(title, session_fields(app, host, s, w), p.header);
    f.render_widget(Paragraph::new(lines), p.header);
    render_session_body(app, f, p, host, s);
}

/// The fields in display order; rows that do not apply are left out.
///
/// As agent-deck's preview: labels and values in the text colour, the
/// status in its colour (bold, as agent-deck's "● Connected", unless the
/// session is stopped or archived), secondary notes (times, the pane's
/// size) dim, hints and stand-ins for a value in italics.
fn session_fields(app: &App, host: &HostId, s: &Session, w: usize) -> Vec<Field> {
    // (another machine's times are of its clock)
    let now = app.now_for(host);
    // (a live pane counts whatever the status says: `recover` leaves it
    // alone and starting it would be refused)
    let live = app.running(host, s);
    let mut out = Vec::with_capacity(10);

    let mut st = Spans::default();
    let mut word = theme::status_label(s.status);
    if s.status != Status::Stopped && s.archived_at.is_none() {
        word = word.add_modifier(Modifier::BOLD);
    }
    push_status(&mut st, s.status, word);
    if let Some(d) = &s.status_detail {
        st.push(": ", theme::text());
        st.push(pretty_detail(d), theme::text());
    }
    dot(&mut st);
    st.push(ago(s.status_updated_at, now), theme::secondary());
    if s.desired_running && !live && s.archived_at.is_none() {
        dot(&mut st);
        let text = match app.keymap.label(Cmd::Recover) {
            Some(k) => format!("was running ({k} recovers)"),
            None => "was running".to_string(),
        };
        push_warning(&mut st, &text);
    }
    if let Some(a) = s.archived_at {
        dot(&mut st);
        st.push(format!("archived {}", ago(a, now)), theme::secondary());
    }
    if let Some(p) = app.pending_of(host, &s.id) {
        dot(&mut st);
        st.push(format!("{p}…"), theme::busy());
    }
    out.push(field("Status", st));

    if let Some(d) = app.last_death(host, s) {
        let mut e = Spans::default();
        let style = if d.cause.is_clean() {
            theme::text()
        } else {
            theme::error()
        };
        e.push(d.summary.clone(), style);
        dot(&mut e);
        e.push(ago(d.at(), now), theme::secondary());
        if let Some(up) = d.uptime_ms {
            dot(&mut e);
            e.push(format!("ran {}", format_age(0, up)), theme::secondary());
        }
        out.push(field("Last exit", e));
    }

    let path = tilde(&s.path, app.settings.home.as_deref());
    let value_w = w.saturating_sub(label_width(w)).max(8);
    out.push(field(
        "Path",
        one(truncate_start(&path, value_w).into_owned(), theme::text()),
    ));

    out.push(field(
        "Group",
        match &s.group {
            Some(g) => one(g.clone(), theme::text()),
            None => one("(ungrouped)", theme::hint()),
        },
    ));

    let tool = s.tool.as_str();
    let mut t = one(tool.to_string(), theme::tool(tool));
    match app.pane(host, s) {
        Some(p) if p.dead => {
            dot(&mut t);
            t.push("pane dead", theme::error());
        }
        Some(p) => {
            dot(&mut t);
            t.push(
                format!("{} {}×{}", p.current_command, p.width, p.height),
                theme::secondary(),
            );
            if p.attached > 0 {
                dot(&mut t);
                t.push("attached", theme::text().add_modifier(Modifier::BOLD));
            }
        }
        None => {}
    }
    out.push(field("Tool", t));

    out.push(field(
        "Account",
        match (&s.account, tool) {
            (Some(a), _) => one(a.clone(), theme::text()),
            // (agent-deck's "tool default")
            (None, "claude") => one("default", theme::hint()),
            (None, _) => none(),
        },
    ));

    let mut id = one(short_id(&s.id).to_string(), theme::text());
    dot(&mut id);
    id.push(format!("tmux {}", s.tmux_session), theme::text());
    out.push(field("Session", id));

    let conv = match &s.tool_session_id {
        Some(c) => {
            let mut v = one(c.clone(), theme::text());
            if !live {
                dot(&mut v);
                if s.tool_resumable {
                    v.push("resumes on start", theme::hint());
                } else {
                    v.push("starts a new one", theme::hint());
                }
            }
            v
        }
        None if tool == "claude" => one("none yet", theme::hint()),
        None => none(),
    };
    out.push(field("Conversation", conv));

    let mut act = one(format!("created {}", ago(s.created_at, now)), theme::text());
    if let Some(t) = s.started_at {
        dot(&mut act);
        act.push(format!("started {}", ago(t, now)), theme::text());
    }
    dot(&mut act);
    act.push(
        format!("active {}", ago(app.activity_ms(host, s), now)),
        theme::text(),
    );
    out.push(field("Activity", act));

    let siblings = app.world(host).map_or(&[][..], |w| &w.sessions[..]);
    let children = siblings
        .iter()
        .filter(|c| c.parent_id.as_deref() == Some(s.id.as_str()))
        .count();
    let mut fam = Spans::default();
    if let Some(pid) = &s.parent_id {
        // (a parent is always on the same machine)
        let parent = siblings
            .iter()
            .find(|p| p.id == *pid)
            .map_or("?", |p| p.title.as_str());
        fam.push("child of ", theme::text());
        fam.push(
            parent.to_string(),
            theme::text().add_modifier(Modifier::BOLD),
        );
    }
    if children > 0 {
        if fam.width > 0 {
            dot(&mut fam);
        }
        let word = if children == 1 { "child" } else { "children" };
        fam.push(format!("{children} {word}"), theme::text());
    }
    out.push(field("Family", if fam.width > 0 { fam } else { none() }));
    out
}

fn render_session_body(app: &App, f: &mut Frame<'_>, p: PreviewAreas, host: &HostId, s: &Session) {
    let area = p.body;
    let entry = app
        .preview
        .cache
        .get(&SessionKey::new(host.clone(), s.id.clone()));
    let pane = app.pane(host, s);
    // Another machine that is not connected: what was captured before, or
    // a line saying so (nothing is asked for meanwhile).
    if let Some(w) = app.world(host).filter(|w| !w.live()) {
        let (state, why) = not_live_words(host, w.link.as_ref());
        match entry.filter(|e| e.error.is_none() && !e.lines.is_empty()) {
            Some(e) => {
                // (the capture time is of that machine's clock)
                let note = format!(
                    "{state} · captured {}",
                    ago(e.captured_at_ms, app.now_for(host))
                );
                rule(f, p.separator, "Output", &note);
                let h = usize::from(area.height);
                let start = e.lines.len().saturating_sub(h);
                let lines: Vec<Line<'static>> = e.lines[start..]
                    .iter()
                    .map(|l| {
                        Line::from(
                            l.spans
                                .iter()
                                .map(|sp| {
                                    ratatui::text::Span::styled(
                                        sp.content.clone(),
                                        super::dimmed_style(sp.style),
                                    )
                                })
                                .collect::<Vec<_>>(),
                        )
                    })
                    .collect();
                f.render_widget(Paragraph::new(lines), area);
            }
            None => {
                rule(f, p.separator, "Output", "");
                if area.height > 0 && area.width > 0 {
                    let text = why;
                    f.render_widget(
                        Paragraph::new(super::wrap(
                            &[Line::styled(text, theme::hint())],
                            usize::from(area.width),
                        )),
                        area,
                    );
                }
            }
        }
        return;
    }
    // Ended, with the last lines recorded when it ended.
    if pane.is_none() && !s.status.is_live() {
        if let Some(e) = entry.filter(|e| e.recorded && e.error.is_none()) {
            rule(f, p.separator, "Output", "last output before it ended");
            let h = usize::from(area.height);
            let start = e.lines.len().saturating_sub(h);
            f.render_widget(Paragraph::new(e.lines[start..].to_vec()), area);
            return;
        }
        rule(f, p.separator, "Output", "");
        render_not_running(f, area, host, s);
        return;
    }
    let note = match pane {
        Some(p) if p.dead => "pane dead",
        Some(_) => "live",
        None => "",
    };
    rule(f, p.separator, "Output", note);
    if area.height == 0 || area.width == 0 {
        return;
    }
    let msg = |text: &str, style: Style| Paragraph::new(Line::styled(text.to_string(), style));
    match entry {
        Some(e) if e.error.is_none() => {
            if e.lines.is_empty() {
                f.render_widget(msg("no output yet", theme::hint()), area);
                return;
            }
            let h = usize::from(area.height);
            let start = e.lines.len().saturating_sub(h);
            f.render_widget(Paragraph::new(e.lines[start..].to_vec()), area);
        }
        Some(e) => {
            let p = match &e.error {
                Some(PreviewError::NotRunning) => msg("not running", theme::hint()),
                Some(PreviewError::Failed(m)) => {
                    msg(&format!("preview failed: {m}"), theme::error_text())
                }
                None => msg("", theme::text()),
            };
            f.render_widget(p, area);
        }
        None => f.render_widget(msg("capturing…", theme::hint()), area),
    }
}

/// Why another machine's output is not shown live, by its state: a few
/// words for the output rule, and a sentence for the body. The sentence
/// says the output shows once it is connected only where connecting
/// helps.
fn not_live_words(host: &HostId, link: Option<&crate::tui::app::Link>) -> (String, String) {
    use crate::core::hosts::HostState;
    let once = "its output shows once it is connected";
    let Some(l) = link else {
        return (
            "not connected".into(),
            format!("{host} is not connected: {once}"),
        );
    };
    if let Some(e) = &l.worker_died {
        return (
            "no longer watched".into(),
            format!("{host} is no longer watched ({e}): restart agent-swarm"),
        );
    }
    match &l.state {
        HostState::NotConnected => (
            "not connected".into(),
            format!("{host} is not connected: {once}"),
        ),
        HostState::Lost => (
            "connection lost".into(),
            format!("the connection to {host} was lost: {once}"),
        ),
        HostState::Waiting | HostState::Connecting => {
            ("connecting".into(), format!("{host} is connecting: {once}"))
        }
        HostState::Connected => (
            "waiting for its first answer".into(),
            format!("{host} is connected, waiting for its first answer"),
        ),
        s @ HostState::Failed(f) => {
            let label = s.label().trim_start_matches("⚠ ");
            if f.connection_open {
                (label.into(), format!("{host}: {label} ({})", f.detail))
            } else {
                (label.into(), format!("{host}: {label}: {once}"))
            }
        }
    }
}

/// The body of a session without a pane: what it is (the keys for what
/// can be done with it are in the footer).
fn render_not_running(f: &mut Frame<'_>, area: Rect, host: &HostId, s: &Session) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let mut head = Spans::default();
    head.push(" ", theme::text());
    head.push(glyph(s.status), status_style(s.status));
    head.push("  ", theme::text());
    let mut lines = Vec::with_capacity(4);
    if s.archived_at.is_some() {
        head.push("Archived", theme::text().add_modifier(Modifier::BOLD));
        lines.push(head.line());
        lines.push(Line::from(""));
        lines.push(Line::from(
            " It cannot be started until it is unarchived:".to_string(),
        ));
        lines.push(Line::styled(
            format!(" {}", crate::tui::app::unarchive_command(host, &s.id)),
            theme::text().add_modifier(Modifier::BOLD),
        ));
    } else {
        let what = if s.status == Status::Error {
            "Ended with an error"
        } else {
            "Not running"
        };
        head.push(what, theme::text().add_modifier(Modifier::BOLD));
        if let (Some(c), true) = (&s.tool_session_id, s.tool_resumable) {
            head.push(
                format!(" · starting resumes conversation {}", short_id(c)),
                theme::hint(),
            );
        }
        lines.push(head.line());
    }
    f.render_widget(Paragraph::new(lines), area);
}

// ----- group and machine ---------------------------------------------------------

/// A group header of machine `host` (`group`: `Some(name)`, a name of
/// `None` for the ungrouped sessions), or the machine's own row (`group`:
/// `None`): its counts, whether it is folded, its sessions.
fn render_group(
    app: &App,
    f: &mut Frame<'_>,
    p: PreviewAreas,
    host: &HostId,
    group: Option<Option<&str>>,
    (total, counts): (usize, &Counts),
    collapsed: bool,
) {
    let w = usize::from(p.header.width);
    let (label, style) = match group {
        Some(Some(n)) => (n, theme::section()),
        Some(None) => (
            "(ungrouped)",
            theme::section().add_modifier(Modifier::ITALIC),
        ),
        None => (host.label(), theme::heading()),
    };
    let arrow = if collapsed { "▸ " } else { "▾ " };
    let title = title_line(
        &format!("{arrow}{label}"),
        style,
        Spans::default(),
        badges(counts, &BADGES),
        w,
    );

    let mut sessions = one(
        total.to_string(),
        theme::text().add_modifier(Modifier::BOLD),
    );
    for st in crate::tui::app::STATUS_CYCLE.iter().filter_map(|s| *s) {
        let n = counts[status_index(st)];
        if n > 0 {
            dot(&mut sessions);
            sessions.push(format!("{} {n}", glyph(st)), theme::status_count(st));
            sessions.push(format!(" {st}"), theme::status_label(st));
        }
    }
    let mut fields = vec![
        field("Sessions", sessions),
        field(
            "State",
            one(
                match (group.is_some(), collapsed) {
                    (true, true) => "collapsed",
                    (false, true) => "folded",
                    (_, false) => "expanded",
                },
                theme::text(),
            ),
        ),
    ];
    let link = app
        .world(host)
        .and_then(|w| w.link.as_ref().map(|l| (l, w.dimmed())))
        .filter(|_| group.is_none());
    if group.is_none() {
        fields.push(field(
            "Machine",
            match link {
                _ if host.is_local() => one("this machine", theme::text()),
                Some((l, _)) => one(
                    l.hostname.as_ref().map_or_else(
                        || "another machine".to_string(),
                        |h| format!("another machine ({h})"),
                    ),
                    theme::text(),
                ),
                None => one("another machine", theme::hint()),
            },
        ));
    }
    // Another machine's connection, in full (wrapped: a failure's reason
    // can be long), before its sessions.
    let machine_lines: Vec<Line<'static>> = match link {
        Some((l, dimmed)) => {
            let bw = usize::from(p.body.width).max(1);
            let mut out = Vec::new();
            for (label, value) in super::hosts::fields(app, host, l, dimmed) {
                let mut sp = Spans::default();
                sp.push(fit(label, 13), theme::text());
                sp.push(" ", theme::text());
                sp.extend(value);
                out.extend(super::wrap(&[sp.line()], bw));
            }
            out.push(Line::from(""));
            out
        }
        None => Vec::new(),
    };
    f.render_widget(
        Paragraph::new(header_lines(title, fields, p.header)),
        p.header,
    );
    rule(f, p.separator, "Sessions", "");

    let area = p.body;
    if area.height == 0 || area.width == 0 {
        return;
    }
    // Members (all of them, also while collapsed); the keys for the group
    // are in the footer.
    let bw = usize::from(area.width);
    let room = usize::from(area.height).saturating_sub(machine_lines.len());
    let members: Vec<&Session> = app
        .world(host)
        .map(|w| {
            w.sessions
                .iter()
                .filter(|s| group.is_none_or(|g| s.group.as_deref() == g))
                .collect()
        })
        .unwrap_or_default();
    let mut lines: Vec<Line<'static>> = machine_lines;
    let show = if members.len() > room {
        room.saturating_sub(1)
    } else {
        members.len()
    };
    for s in &members[..show] {
        let mut l = Spans::default();
        l.push(" ", theme::text());
        l.push(glyph(s.status), status_style(s.status));
        l.push(" ", theme::text());
        let mut right = Spans::default();
        right.push(s.status.to_string(), theme::status_word(s.status));
        right.push(" · ", theme::muted());
        right.push(
            format_age(app.activity_ms(host, s), app.now_for(host)),
            theme::secondary(),
        );
        let title_w = bw.saturating_sub(l.width + right.width + 2);
        l.push(fit(&s.title, title_w), theme::text());
        l.push("  ", theme::text());
        l.extend(right);
        lines.push(l.clip(bw).line());
    }
    if show < members.len() {
        lines.push(Line::styled(
            format!(" +{} more", members.len() - show),
            theme::hint(),
        ));
    }
    if members.is_empty() {
        let loaded = app.world(host).is_some_and(|w| w.loaded);
        let text = if group.is_some() {
            " No sessions in this group."
        } else if link.is_some() && !loaded {
            " Its sessions show once it is connected."
        } else {
            " No sessions on this machine."
        };
        lines.push(Line::styled(text, theme::hint()));
    }
    f.render_widget(Paragraph::new(lines), area);
}
