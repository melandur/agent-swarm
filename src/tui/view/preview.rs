//! The preview: a title line and labelled fields about the selected
//! session (or group), then an "Output" rule and the live pane — or the
//! recorded last lines of a dead session, or what can be done with it.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::Paragraph;

use super::{BADGES, Spans, ago, badges, pretty_detail, push_status, push_warning};
use crate::core::model::{Session, Status};
use crate::core::util::{format_age, short_id};
use crate::tui::app::{App, PreviewError};
use crate::tui::keys::Cmd;
use crate::tui::layout::PreviewAreas;
use crate::tui::rows::{Counts, Row, status_index};
use crate::tui::text::{fit, tilde, truncate, truncate_start, width};
use crate::tui::theme::{self, glyph, status_style};

pub(super) fn render(app: &App, f: &mut Frame<'_>, p: PreviewAreas) {
    match app.selected_row() {
        Some(Row::Session { index, .. }) => {
            if let Some(s) = app.sessions.get(*index) {
                render_session(app, f, p, s);
            }
        }
        Some(Row::Group {
            name,
            total,
            counts,
            collapsed,
        }) => render_group(app, f, p, name.as_deref(), *total, counts, *collapsed),
        None => {
            let text = if app.loaded {
                "No session selected."
            } else {
                "loading…"
            };
            f.render_widget(
                Paragraph::new(Line::styled(text, theme::secondary())),
                p.header,
            );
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

fn chip(s: &mut Spans<'static>, text: &str, color: Color) {
    if s.width > 0 {
        s.push(" ", theme::text());
    }
    s.push(format!(" {text} "), theme::chip(color));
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

/// A key cap and what it does, for action lists in the body; nothing for
/// an unbound action.
fn action(app: &App, cmd: Cmd, what: &str) -> Option<Line<'static>> {
    let key = app.keymap.label(cmd)?;
    let mut s = Spans::default();
    s.push(format!(" {key:^5} "), theme::key_chip());
    s.push(format!("  {what}"), theme::text());
    Some(s.line())
}

// ----- session -----------------------------------------------------------------

fn render_session(app: &App, f: &mut Frame<'_>, p: PreviewAreas, s: &Session) {
    let w = usize::from(p.header.width);
    let mut status = Spans::default();
    push_status(&mut status, s.status);
    let mut chips = Spans::default();
    chip(
        &mut chips,
        s.tool.as_str(),
        theme::tool_color(s.tool.as_str()),
    );
    if let Some(g) = &s.group {
        chip(&mut chips, &truncate(g, 20), Color::Cyan);
    }
    let title = title_line(&s.title, theme::heading(), status, chips, w);
    let lines = header_lines(title, session_fields(app, s, w), p.header);
    f.render_widget(Paragraph::new(lines), p.header);
    render_session_body(app, f, p, s);
}

/// The fields in display order; rows that do not apply are left out.
fn session_fields(app: &App, s: &Session, w: usize) -> Vec<Field> {
    let now = app.now.wall_ms;
    let live = s.status.is_live();
    let mut out = Vec::with_capacity(10);

    let mut st = Spans::default();
    push_status(&mut st, s.status);
    if let Some(d) = &s.status_detail {
        st.push(": ", theme::text());
        st.push(pretty_detail(d), theme::text());
    }
    dot(&mut st);
    st.push(ago(s.status_updated_at, now), theme::text());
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
        st.push(format!("archived {}", ago(a, now)), theme::text());
    }
    if let Some(p) = app.pending.get(&s.id) {
        dot(&mut st);
        st.push(format!("{p}…"), theme::busy());
    }
    out.push(field("Status", st));

    if let Some(d) = app.last_death(s) {
        let mut e = Spans::default();
        let style = if d.cause.is_clean() {
            theme::text()
        } else {
            theme::error()
        };
        e.push(d.summary.clone(), style);
        dot(&mut e);
        e.push(ago(d.at(), now), theme::text());
        if let Some(up) = d.uptime_ms {
            dot(&mut e);
            e.push(format!("ran {}", format_age(0, up)), theme::text());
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
            None => one("(ungrouped)", theme::secondary()),
        },
    ));

    let tool = s.tool.as_str();
    let mut t = one(tool.to_string(), Style::new().fg(theme::tool_color(tool)));
    match app.pane(s) {
        Some(p) if p.dead => {
            dot(&mut t);
            t.push("pane dead", theme::error());
        }
        Some(p) => {
            dot(&mut t);
            t.push(
                format!("{} {}×{}", p.current_command, p.width, p.height),
                theme::text(),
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
            (None, "claude") => one("default", theme::text()),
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
                    v.push("resumes on start", theme::text());
                } else {
                    v.push("starts a new one", theme::text());
                }
            }
            v
        }
        None if tool == "claude" => one("none yet", theme::secondary()),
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
        format!("active {}", ago(app.activity_ms(s), now)),
        theme::text(),
    );
    out.push(field("Activity", act));

    let children = app
        .sessions
        .iter()
        .filter(|c| c.parent_id.as_deref() == Some(s.id.as_str()))
        .count();
    let mut fam = Spans::default();
    if let Some(pid) = &s.parent_id {
        let parent = app.session(pid).map_or("?", |p| p.title.as_str());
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

fn render_session_body(app: &App, f: &mut Frame<'_>, p: PreviewAreas, s: &Session) {
    let area = p.body;
    let entry = app.preview.cache.get(&s.id);
    let pane = app.pane(s);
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
        render_not_running(app, f, area, s);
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
                f.render_widget(msg("no output yet", theme::secondary()), area);
                return;
            }
            let h = usize::from(area.height);
            let start = e.lines.len().saturating_sub(h);
            f.render_widget(Paragraph::new(e.lines[start..].to_vec()), area);
        }
        Some(e) => {
            let p = match &e.error {
                Some(PreviewError::NotRunning) => msg("not running", status_style(Status::Stopped)),
                Some(PreviewError::Failed(m)) => {
                    msg(&format!("preview failed: {m}"), Style::new().fg(Color::Red))
                }
                None => msg("", theme::text()),
            };
            f.render_widget(p, area);
        }
        None => f.render_widget(msg("capturing…", theme::secondary()), area),
    }
}

/// The body of a session without a pane: what it is and what can be done.
fn render_not_running(app: &App, f: &mut Frame<'_>, area: Rect, s: &Session) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let mut head = Spans::default();
    head.push(" ", theme::text());
    head.push(glyph(s.status), status_style(s.status));
    head.push("  ", theme::text());
    let mut lines = Vec::with_capacity(10);
    if s.archived_at.is_some() {
        head.push("Archived", theme::text().add_modifier(Modifier::BOLD));
        lines.push(head.line());
        lines.push(Line::from(""));
        lines.push(Line::from(
            " It cannot be started until it is unarchived:".to_string(),
        ));
        lines.push(Line::styled(
            format!(" agent-swarm session unarchive {}", short_id(&s.id)),
            theme::text().add_modifier(Modifier::BOLD),
        ));
        if let Some(l) = action(app, Cmd::ToggleArchived, "hide archived sessions") {
            lines.push(Line::from(""));
            lines.push(l);
        }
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
                theme::text(),
            );
        }
        lines.push(head.line());
        lines.push(Line::from(""));
        lines.extend(
            [
                (Cmd::Attach, "start and attach"),
                (Cmd::Start, "start in the background"),
                (Cmd::NewChild, "new child session"),
                (Cmd::Rename, "rename"),
                (Cmd::Move, "move to a group"),
                (Cmd::Delete, "delete"),
            ]
            .into_iter()
            .filter_map(|(cmd, what)| action(app, cmd, what)),
        );
    }
    f.render_widget(Paragraph::new(lines), area);
}

// ----- group -------------------------------------------------------------------

fn render_group(
    app: &App,
    f: &mut Frame<'_>,
    p: PreviewAreas,
    name: Option<&str>,
    total: usize,
    counts: &Counts,
    collapsed: bool,
) {
    let w = usize::from(p.header.width);
    let (label, style) = match name {
        Some(n) => (n, theme::heading()),
        None => (
            "(ungrouped)",
            theme::heading().add_modifier(Modifier::ITALIC),
        ),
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
            sessions.push(format!("{} {n}", glyph(st)), status_style(st));
            sessions.push(format!(" {st}"), theme::text());
        }
    }
    let fields = vec![
        field("Sessions", sessions),
        field(
            "State",
            one(
                if collapsed { "collapsed" } else { "expanded" },
                theme::text(),
            ),
        ),
    ];
    f.render_widget(
        Paragraph::new(header_lines(title, fields, p.header)),
        p.header,
    );
    rule(f, p.separator, "Sessions", "");

    let area = p.body;
    if area.height == 0 || area.width == 0 {
        return;
    }
    // Members (all of them, also while collapsed), then the actions.
    let bw = usize::from(area.width);
    let h = usize::from(area.height);
    let actions = if h >= 6 { 2 } else { 0 };
    let room = h - actions;
    let members: Vec<&Session> = app
        .sessions
        .iter()
        .filter(|s| s.group.as_deref() == name)
        .collect();
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(h);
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
        right.push(s.status.to_string(), super::word_style(s.status));
        right.push(" · ", theme::muted());
        right.push(
            format_age(app.activity_ms(s), app.now.wall_ms),
            theme::text(),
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
            theme::secondary(),
        ));
    }
    if members.is_empty() {
        lines.push(Line::styled(
            " No sessions in this group.",
            theme::secondary(),
        ));
    }
    if actions > 0 {
        while lines.len() < h - 1 {
            lines.push(Line::from(""));
        }
        let mut a = Spans::default();
        for (cmd, what) in [
            (Cmd::Attach, if collapsed { "expand" } else { "collapse" }),
            (Cmd::New, "new session here"),
            (Cmd::Delete, "delete group"),
        ] {
            let Some(k) = app.keymap.label(cmd) else {
                continue;
            };
            if a.width > 0 {
                a.push("  ", theme::text());
            }
            a.push(format!(" {k} "), theme::key_chip());
            a.push(format!(" {what}"), theme::text());
        }
        lines.push(a.clip(bw).line());
    }
    f.render_widget(Paragraph::new(lines), area);
}
