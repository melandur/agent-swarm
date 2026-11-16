//! Rendering: a pure function of [`App`] into a ratatui [`Frame`].

use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph, Wrap};

use crate::core::model::{Session, Status};
use crate::core::util::{format_age, short_id};
use crate::tui::app::{App, Confirm, Dialog, Level, Mode, NewField, NewForm, PreviewError, Prompt};
use crate::tui::input::TextInput;
use crate::tui::layout::{self, Areas, PreviewAreas};
use crate::tui::rows::{Counts, Row, status_index};
use crate::tui::text::{fit, tilde, truncate, truncate_start, width};

/// Display order of statuses in summaries (most urgent first).
const SUMMARY_ORDER: [Status; 6] = [
    Status::Waiting,
    Status::Error,
    Status::Running,
    Status::Starting,
    Status::Idle,
    Status::Stopped,
];

pub fn glyph(s: Status) -> &'static str {
    match s {
        Status::Starting => "◌",
        Status::Running => "●",
        Status::Waiting => "◉",
        Status::Idle => "○",
        Status::Stopped => "■",
        Status::Error => "✗",
    }
}

pub fn status_style(s: Status) -> Style {
    match s {
        Status::Starting => Style::new().fg(Color::Cyan),
        Status::Running => Style::new().fg(Color::Green),
        Status::Waiting => Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD),
        Status::Idle => Style::new().fg(Color::Gray),
        Status::Stopped => Style::new().fg(Color::DarkGray),
        Status::Error => Style::new().fg(Color::Red).add_modifier(Modifier::BOLD),
    }
}

fn dim() -> Style {
    Style::new().fg(Color::DarkGray)
}

fn key_style() -> Style {
    Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD)
}

fn border_style() -> Style {
    Style::new().fg(Color::DarkGray)
}

/// Draw the whole UI.
pub fn render(app: &App, f: &mut Frame<'_>) {
    let area = f.area();
    let a = layout::compute(area);
    render_list(app, f, &a);
    if let Some(p) = a.preview {
        render_preview(app, f, p);
    }
    if let Some(h) = a.hints {
        render_hints(app, f, h);
    } else if let (Mode::Filter(input), Some(s)) = (&app.mode, a.summary) {
        // No hints line: the filter input takes the summary line.
        render_filter_input(f, s, input);
    }
    if let Some(s) = a.summary {
        if !(a.hints.is_none() && matches!(app.mode, Mode::Filter(_))) {
            render_summary(app, f, s);
        }
    }
    match &app.mode {
        Mode::Help => render_help(app, f, area),
        Mode::Dialog(d) => render_dialog(app, f, area, d),
        Mode::Normal | Mode::Filter(_) => {}
    }
    if app.settings.no_color {
        strip_colors(f.buffer_mut());
    }
}

/// `NO_COLOR`: drop every foreground/background colour from the frame
/// (pane previews included); bold, reverse, underline etc. stay, so the
/// selection and the status glyphs remain readable.
pub fn strip_colors(buf: &mut ratatui::buffer::Buffer) {
    for cell in buf.content.iter_mut() {
        cell.set_fg(Color::Reset);
        cell.set_bg(Color::Reset);
        cell.underline_color = Color::Reset;
    }
}

// ----- list ------------------------------------------------------------------

fn render_list(app: &App, f: &mut Frame<'_>, a: &Areas) {
    let inner = a.list_inner;
    if a.borders {
        let mut title = vec![Span::styled(
            " agent-swarm ",
            Style::new().add_modifier(Modifier::BOLD),
        )];
        if let Some(g) = &app.settings.scope_group {
            title.push(Span::styled(
                format!("· {} ", truncate(g, 20)),
                Style::new().fg(Color::Cyan),
            ));
        }
        if app.loaded {
            title.push(Span::styled(
                format!("{} ", app.active_sessions().count()),
                dim(),
            ));
        }
        if app.show_archived {
            title.push(Span::styled("+archived ", dim()));
        }
        let mut block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(border_style())
            .title(Line::from(title));
        if app.filtering() {
            let mut t = String::from(" ");
            if let Some(st) = app.status_filter {
                t.push_str(&format!("[{st}] "));
            }
            if !app.filter.trim().is_empty() {
                t.push_str(&format!("/{} ", app.filter.trim()));
            }
            block = block.title_bottom(Line::styled(
                truncate(&t, usize::from(a.list.width.saturating_sub(4))).into_owned(),
                Style::new().fg(Color::Yellow),
            ));
        }
        f.render_widget(block, a.list);
    }
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let w = usize::from(inner.width);
    let h = usize::from(inner.height);
    if app.rows.is_empty() {
        let msg = if !app.loaded {
            vec![Line::styled("loading…", dim())]
        } else if app.sessions.is_empty() && app.settings.scope_group.is_some() {
            vec![
                Line::from(format!(
                    "No sessions in group '{}'.",
                    app.settings.scope_group.as_deref().unwrap_or("")
                )),
                Line::from(""),
                Line::from(vec![
                    Span::raw("Press "),
                    Span::styled("n", key_style()),
                    Span::raw(" to create one."),
                ]),
            ]
        } else if app.sessions.is_empty() {
            vec![
                Line::from("No sessions yet."),
                Line::from(""),
                Line::from(vec![
                    Span::raw("Press "),
                    Span::styled("n", key_style()),
                    Span::raw(" to create one."),
                ]),
            ]
        } else {
            vec![
                Line::from("Nothing matches the filter."),
                Line::from(vec![
                    Span::styled("Esc", key_style()),
                    Span::raw(" clears it."),
                ]),
            ]
        };
        f.render_widget(Paragraph::new(msg).wrap(Wrap { trim: true }), inner);
        return;
    }
    // Keep the selection visible even if the frame size and the app's idea
    // of it disagree for a moment.
    let mut scroll = app.scroll.min(app.rows.len().saturating_sub(1));
    if app.selected < scroll {
        scroll = app.selected;
    } else if app.selected >= scroll + h {
        scroll = app.selected + 1 - h;
    }
    let lines: Vec<Line<'_>> = app
        .rows
        .iter()
        .enumerate()
        .skip(scroll)
        .take(h)
        .map(|(i, r)| row_line(app, r, i == app.selected, w))
        .collect();
    f.render_widget(Paragraph::new(lines), inner);
}

fn counts_spans(counts: &Counts, only: &[Status]) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    for st in only {
        let n = counts[status_index(*st)];
        if n > 0 {
            if !out.is_empty() {
                out.push(Span::raw(" "));
            }
            out.push(Span::styled(
                format!("{}{n}", glyph(*st)),
                status_style(*st),
            ));
        }
    }
    out
}

fn spans_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(|s| width(&s.content)).sum()
}

fn row_line<'a>(app: &'a App, row: &Row, selected: bool, w: usize) -> Line<'a> {
    let marker = if selected { "›" } else { " " };
    let mut spans: Vec<Span<'a>> = vec![Span::styled(
        marker,
        Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD),
    )];
    match row {
        Row::Group {
            name,
            collapsed,
            total,
            counts,
        } => {
            let arrow = if *collapsed { "▸ " } else { "▾ " };
            let right = counts_spans(counts, &[Status::Waiting, Status::Error, Status::Running]);
            let right_w = spans_width(&right);
            let count = format!(" ({total})");
            let fixed = 1 + 2 + width(&count) + if right_w > 0 { right_w + 1 } else { 0 };
            let name_w = w.saturating_sub(fixed);
            let (label, style) = match name {
                Some(n) => (n.as_str(), Style::new().add_modifier(Modifier::BOLD)),
                None => (
                    "(ungrouped)",
                    Style::new().add_modifier(Modifier::ITALIC | Modifier::BOLD),
                ),
            };
            spans.push(Span::styled(arrow, dim()));
            let label = truncate(label, name_w).into_owned();
            let pad = name_w.saturating_sub(width(&label));
            spans.push(Span::styled(label, style));
            spans.push(Span::styled(count, dim()));
            spans.push(Span::raw(" ".repeat(pad)));
            if right_w > 0 && w >= fixed + 4 {
                spans.push(Span::raw(" "));
                spans.extend(right);
            }
        }
        Row::Session { index, depth } => {
            let Some(s) = app.sessions.get(*index) else {
                return Line::from(spans);
            };
            let indent = if *depth == 0 {
                String::new()
            } else {
                format!("{}└ ", "  ".repeat((*depth - 1).min(6)))
            };
            let indent_w = width(&indent);
            // Right column: pending action, or tool + age.
            let (right, right_style) = match app.pending.get(&s.id) {
                Some(p) => (format!("{p}…"), Style::new().fg(Color::Magenta)),
                None if s.archived_at.is_some() && w >= 22 => ("archived".into(), dim()),
                None => {
                    let age = format_age(app.activity_ms(s), app.now.wall_ms);
                    if w >= 34 {
                        (format!("{} {age:>3}", fit(s.tool.as_str(), 6)), dim())
                    } else if w >= 22 {
                        (format!("{age:>3}"), dim())
                    } else {
                        (String::new(), dim())
                    }
                }
            };
            let right_w = width(&right);
            let fixed = 1 + indent_w + 2 + if right_w > 0 { right_w + 1 } else { 0 };
            let title_w = w.saturating_sub(fixed);
            spans.push(Span::styled(indent, dim()));
            spans.push(Span::styled(glyph(s.status), status_style(s.status)));
            spans.push(Span::raw(" "));
            let title = fit(&s.title, title_w);
            let title_style = if s.archived_at.is_some() {
                dim().add_modifier(Modifier::ITALIC)
            } else if s.status == Status::Stopped {
                Style::new().fg(Color::Gray)
            } else {
                Style::new()
            };
            spans.push(Span::styled(title, title_style));
            if right_w > 0 {
                spans.push(Span::raw(" "));
                spans.push(Span::styled(right, right_style));
            }
        }
    }
    // Pad to the full width so the highlight spans the row.
    let used = spans_width(&spans);
    if used < w {
        spans.push(Span::raw(" ".repeat(w - used)));
    }
    let line = Line::from(spans);
    if selected {
        line.style(Style::new().add_modifier(Modifier::REVERSED))
    } else {
        line
    }
}

// ----- preview -----------------------------------------------------------------

fn render_preview(app: &App, f: &mut Frame<'_>, p: PreviewAreas) {
    let title = match app.selected_row() {
        Some(Row::Session { index, .. }) => app
            .sessions
            .get(*index)
            .map(|s| s.title.clone())
            .unwrap_or_default(),
        Some(Row::Group { name, .. }) => name.clone().unwrap_or_else(|| "(ungrouped)".into()),
        None => String::new(),
    };
    let title_w = usize::from(p.outer.width.saturating_sub(4));
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(border_style())
        .title(Line::styled(
            format!(" {} ", truncate(&title, title_w.saturating_sub(2))),
            Style::new().add_modifier(Modifier::BOLD),
        ));
    f.render_widget(block, p.outer);
    if p.separator.height > 0 {
        f.render_widget(
            Paragraph::new(Line::styled(
                "─".repeat(usize::from(p.separator.width)),
                border_style(),
            )),
            p.separator,
        );
    }
    match app.selected_row() {
        Some(Row::Session { index, .. }) => {
            if let Some(s) = app.sessions.get(*index) {
                render_session_header(app, f, p.header, s);
                render_session_body(app, f, p.body, s);
            }
        }
        Some(Row::Group {
            name,
            total,
            counts,
            collapsed,
        }) => {
            let mut lines = vec![Line::from(vec![
                Span::styled("group ", dim()),
                Span::styled(
                    name.clone().unwrap_or_else(|| "(ungrouped)".into()),
                    Style::new().add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!(" · {total} session{}", if *total == 1 { "" } else { "s" }),
                    dim(),
                ),
            ])];
            let mut c = counts_spans(counts, &SUMMARY_ORDER);
            if !c.is_empty() {
                c.insert(0, Span::raw(""));
                lines.push(Line::from(c));
            }
            f.render_widget(Paragraph::new(lines), p.header);
            let hint = vec![
                Line::from(""),
                Line::from(vec![
                    Span::styled("Enter", key_style()),
                    Span::raw(if *collapsed {
                        " expand  "
                    } else {
                        " collapse  "
                    }),
                    Span::styled("n", key_style()),
                    Span::raw(" new session in this group"),
                ]),
            ];
            f.render_widget(Paragraph::new(hint).wrap(Wrap { trim: true }), p.body);
        }
        None => {
            let text = if app.loaded {
                "No session selected."
            } else {
                "loading…"
            };
            f.render_widget(Paragraph::new(Line::styled(text, dim())), p.header);
        }
    }
}

fn render_session_header(app: &App, f: &mut Frame<'_>, area: Rect, s: &Session) {
    let w = usize::from(area.width);
    let now = app.now.wall_ms;
    let mut l1 = vec![Span::styled(
        format!("{} {}", glyph(s.status), s.status),
        status_style(s.status),
    )];
    // Ended sessions: how the last launch ended (cause, how long it ran).
    match app.last_death(s) {
        Some(d) => {
            let style = if d.cause.is_clean() {
                dim()
            } else {
                Style::new().fg(Color::Red)
            };
            l1.push(Span::styled(format!(": {}", d.summary), style));
            l1.push(Span::styled(
                format!(" · {} ago", format_age(d.at(), now)),
                dim(),
            ));
        }
        None => {
            if let Some(d) = &s.status_detail {
                l1.push(Span::styled(format!(": {d}"), dim()));
            }
            l1.push(Span::styled(
                format!(" · {} ago", format_age(s.status_updated_at, now)),
                dim(),
            ));
        }
    }
    if s.desired_running && !s.status.is_live() && s.archived_at.is_none() {
        l1.push(Span::styled(
            " · was running (v recovers)",
            Style::new().fg(Color::Yellow),
        ));
    }
    if let Some(a) = s.archived_at {
        l1.push(Span::styled(
            format!(" · archived {} ago", format_age(a, now)),
            dim(),
        ));
    }
    if let Some(p) = app.pending.get(&s.id) {
        l1.push(Span::styled(
            format!(" · {p}…"),
            Style::new().fg(Color::Magenta),
        ));
    }
    let path = tilde(&s.path, app.settings.home.as_deref());
    let mut l2 = vec![
        Span::styled(s.tool.as_str().to_string(), Style::new().fg(Color::Cyan)),
        Span::styled(" · ", dim()),
    ];
    let mut extra = String::new();
    if let Some(a) = &s.account {
        extra.push_str(&format!(" · account {a}"));
    }
    if let Some(g) = &s.group {
        extra.push_str(&format!(" · group {g}"));
    }
    let path_w = w.saturating_sub(width(s.tool.as_str()) + 3 + width(&extra));
    l2.push(Span::raw(truncate_start(&path, path_w.max(8)).into_owned()));
    l2.push(Span::styled(extra, dim()));
    let mut l3 = format!("id {} · tmux {}", short_id(&s.id), s.tmux_session);
    if let Some(p) = app.pane(s) {
        if p.dead {
            l3.push_str(" · pane dead");
        } else {
            l3.push_str(&format!(
                " · {} · {}x{}",
                p.current_command, p.width, p.height
            ));
        }
        if p.attached > 0 {
            l3.push_str(" · attached");
        }
    }
    if s.parent_id.is_some() {
        let parent = s
            .parent_id
            .as_deref()
            .and_then(|id| app.session(id))
            .map_or_else(|| "?".to_string(), |p| p.title.clone());
        l3.push_str(&format!(" · parent {parent}"));
    }
    let lines = if area.height >= 3 {
        vec![
            Line::from(l1),
            Line::from(l2),
            Line::styled(truncate(&l3, w).into_owned(), dim()),
        ]
    } else {
        vec![Line::from(l1)]
    };
    f.render_widget(Paragraph::new(lines), area);
}

fn render_session_body(app: &App, f: &mut Frame<'_>, area: Rect, s: &Session) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let entry = app.preview.cache.get(&s.id);
    let has_pane = app.pane(s).is_some();
    // Ended, with the last lines recorded when it ended.
    if !has_pane && !s.status.is_live() {
        if let Some(e) = entry.filter(|e| e.recorded && e.error.is_none()) {
            let h = usize::from(area.height);
            let mut lines = vec![Line::styled(
                "── last output before it ended ──",
                dim().add_modifier(Modifier::ITALIC),
            )];
            let body = h.saturating_sub(1);
            let start = e.lines.len().saturating_sub(body);
            lines.extend(e.lines[start..].iter().cloned());
            f.render_widget(Paragraph::new(lines), area);
            return;
        }
    }
    if s.status == Status::Stopped && !has_pane {
        let lines = vec![
            Line::styled("stopped", status_style(Status::Stopped)),
            Line::from(""),
            Line::from(vec![
                Span::styled("s", key_style()),
                Span::raw(" start   "),
                Span::styled("Enter", key_style()),
                Span::raw(" start and attach"),
            ]),
        ];
        f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), area);
        return;
    }
    match entry {
        Some(e) if e.error.is_none() => {
            let h = usize::from(area.height);
            let start = e.lines.len().saturating_sub(h);
            f.render_widget(Paragraph::new(e.lines[start..].to_vec()), area);
        }
        Some(e) => {
            let text = match &e.error {
                Some(PreviewError::NotRunning) => {
                    Line::styled("not running", status_style(Status::Stopped))
                }
                Some(PreviewError::Failed(msg)) => Line::styled(
                    format!("preview failed: {msg}"),
                    Style::new().fg(Color::Red),
                ),
                None => Line::from(""),
            };
            f.render_widget(Paragraph::new(text).wrap(Wrap { trim: true }), area);
        }
        None => {
            f.render_widget(Paragraph::new(Line::styled("…", dim())), area);
        }
    }
}

// ----- bottom lines ------------------------------------------------------------

const HINTS: &[(&str, &str)] = &[
    ("⏎", "attach"),
    ("n", "new"),
    ("c", "child"),
    ("s", "start"),
    ("x", "stop"),
    ("r", "restart"),
    ("d", "delete"),
    ("R", "rename"),
    ("m", "move"),
    ("a", "ack"),
    ("/", "filter"),
    ("⇥", "status"),
    ("w", "next waiting"),
    ("?", "help"),
    ("q", "quit"),
];

fn render_filter_input(f: &mut Frame<'_>, area: Rect, input: &TextInput) {
    let prefix = "/";
    let w = usize::from(area.width).saturating_sub(1);
    let (shown, cursor) = input.view(w);
    let line = Line::from(vec![Span::styled(prefix, key_style()), Span::raw(shown)]);
    f.render_widget(Paragraph::new(line), area);
    let x = area.x + 1 + u16::try_from(cursor).unwrap_or(0);
    if x < area.x + area.width {
        f.set_cursor_position(Position::new(x, area.y));
    }
}

fn render_hints(app: &App, f: &mut Frame<'_>, area: Rect) {
    if let Mode::Filter(input) = &app.mode {
        render_filter_input(f, area, input);
        return;
    }
    let w = usize::from(area.width);
    if let Some(fl) = &app.flash {
        let style = match fl.level {
            Level::Info => Style::new(),
            Level::Ok => Style::new().fg(Color::Green),
            Level::Error => Style::new().fg(Color::Red).add_modifier(Modifier::BOLD),
        };
        let text = truncate(&fl.text.replace('\n', " "), w.saturating_sub(1)).into_owned();
        f.render_widget(
            Paragraph::new(Line::styled(format!(" {text}"), style)),
            area,
        );
        return;
    }
    if let Some(text) = recover_banner(app) {
        let text = truncate(&text, w.saturating_sub(1)).into_owned();
        f.render_widget(
            Paragraph::new(Line::styled(
                format!(" {text}"),
                Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD),
            )),
            area,
        );
        return;
    }
    let mut spans = vec![Span::raw(" ")];
    let mut used = 1;
    for (k, d) in HINTS {
        let need = width(k) + 1 + width(d) + 2;
        if used + need > w {
            break;
        }
        spans.push(Span::styled(*k, key_style()));
        spans.push(Span::styled(format!(" {d}  "), dim()));
        used += need;
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// The one-line recover banner, when sessions are waiting to be recovered.
pub fn recover_banner(app: &App) -> Option<String> {
    let n = app.recover.count;
    if n == 0 {
        return None;
    }
    let (s, were) = if n == 1 {
        ("session", "was")
    } else {
        ("sessions", "were")
    };
    Some(if app.recover.after_server_exit {
        format!("⚠ {n} {s} {were} running before the last server exit — press v to recover")
    } else {
        format!("⚠ {n} {s} {were} meant to be running but died — press v to recover")
    })
}

fn render_summary(app: &App, f: &mut Frame<'_>, area: Rect) {
    let w = usize::from(area.width);
    // Right side: health indicators (most important, drawn first).
    let mut right: Vec<Span<'static>> = Vec::new();
    if let Some(e) = &app.fatal {
        right.push(Span::styled(e.clone(), Style::new().fg(Color::Red)));
    } else if let Some(e) = &app.pass_error {
        right.push(Span::styled(
            format!("db ✗ {e}"),
            Style::new().fg(Color::Red).add_modifier(Modifier::BOLD),
        ));
    } else if let Some(e) = &app.tmux_error {
        right.push(Span::styled(
            format!("tmux ✗ {e}"),
            Style::new().fg(Color::Red).add_modifier(Modifier::BOLD),
        ));
    } else if let Some(snap) = &app.snapshot {
        if snap.server_running {
            right.push(Span::styled("tmux ✓", dim()));
        } else {
            right.push(Span::styled("tmux: no server", dim()));
        }
    }
    if let Some(ms) = app.pass_ms {
        right.insert(0, Span::styled(format!("pass {ms:.1}ms · "), dim()));
    }
    let max_right = (w / 2).max(w.saturating_sub(40));
    let mut right_w = spans_width(&right);
    if right_w > max_right {
        let text: String = right.iter().map(|s| s.content.as_ref()).collect();
        let style = right.last().map(|s| s.style).unwrap_or_default();
        let t = truncate(&text, max_right).into_owned();
        right_w = width(&t);
        right = vec![Span::styled(t, style)];
    }
    // Left side: counts.
    let counts = crate::tui::rows::count_statuses(app.active_sessions());
    let mut left: Vec<Span<'static>> = vec![Span::raw(" ")];
    let mut first = true;
    for st in SUMMARY_ORDER {
        let n = counts[status_index(st)];
        if n == 0 {
            continue;
        }
        if !first {
            left.push(Span::styled(" · ", dim()));
        }
        first = false;
        left.push(Span::styled(format!("{} {n}", glyph(st)), status_style(st)));
        left.push(Span::styled(format!(" {st}"), dim()));
    }
    if first && app.loaded {
        left.push(Span::styled("no sessions", dim()));
    }
    let avail = w.saturating_sub(right_w + 1);
    let mut used = 0;
    let mut shown: Vec<Span<'static>> = Vec::new();
    for s in left {
        let sw = width(&s.content);
        if used + sw > avail {
            break;
        }
        used += sw;
        shown.push(s);
    }
    let pad = w.saturating_sub(used + right_w);
    shown.push(Span::raw(" ".repeat(pad)));
    shown.extend(right);
    f.render_widget(Paragraph::new(Line::from(shown)), area);
}

// ----- overlays --------------------------------------------------------------

fn centered(area: Rect, w: u16, h: u16) -> Rect {
    let w = w.min(area.width);
    let h = h.min(area.height);
    Rect {
        x: area.x + (area.width - w) / 2,
        y: area.y + (area.height - h) / 2,
        width: w,
        height: h,
    }
}

fn popup(f: &mut Frame<'_>, r: Rect, title: &str, accent: Color) -> Rect {
    f.render_widget(Clear, r);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(accent))
        .title(Line::styled(
            format!(" {title} "),
            Style::new().add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(r);
    f.render_widget(block, r);
    inner
}

fn render_help(app: &App, f: &mut Frame<'_>, area: Rect) {
    let rows: &[(&str, &str)] = &[
        ("j k ↓ ↑", "move"),
        ("g G Home End", "top / bottom"),
        ("PgUp PgDn ^u ^d", "page up / down"),
        ("h l ← →", "collapse / expand group"),
        ("Space", "toggle group"),
        ("Enter", "attach (offers to start a stopped session)"),
        ("n", "new session"),
        ("c", "new child of the selected session"),
        ("s x r", "start / stop / restart"),
        ("d", "delete session or group (asks first)"),
        ("R", "rename"),
        ("m", "move to group (Tab completes)"),
        ("a", "acknowledge a finished turn"),
        ("w", "jump to the next waiting session"),
        ("v", "recover sessions that were running (asks first)"),
        ("A", "show / hide archived sessions"),
        ("/", "filter (title, group, path; Esc clears)"),
        ("Tab S-Tab", "cycle the status filter"),
        ("Esc", "clear filters"),
        ("?", "this help"),
        ("q ^c", "quit"),
    ];
    let mut lines: Vec<Line<'_>> = rows
        .iter()
        .map(|(k, d)| {
            Line::from(vec![
                Span::styled(format!("{k:>16}  "), key_style()),
                Span::raw(*d),
            ])
        })
        .collect();
    lines.push(Line::from(""));
    lines.push(Line::styled(
        format!(
            "Detach from an attached session with {}. Any key closes this help.",
            app.settings.detach_key
        ),
        dim(),
    ));
    let h = u16::try_from(lines.len() + 2).unwrap_or(u16::MAX);
    let r = centered(area, 74, h);
    let inner = popup(f, r, "keys", Color::Cyan);
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

fn render_dialog(app: &App, f: &mut Frame<'_>, area: Rect, d: &Dialog) {
    match d {
        Dialog::Confirm(c) => render_confirm(f, area, c),
        Dialog::New(form) => render_new(app, f, area, form),
        Dialog::Rename(p) => {
            render_prompt(f, area, p, "Rename", "title", "Enter save · Esc cancel")
        }
        Dialog::Move(p) => render_prompt(
            f,
            area,
            p,
            "Move to group",
            "group",
            "Enter move · Tab complete · empty = ungrouped · Esc cancel",
        ),
    }
}

fn render_confirm(f: &mut Frame<'_>, area: Rect, c: &Confirm) {
    let w = 60u16.min(area.width);
    let text_w = usize::from(w.saturating_sub(4)).max(1);
    let msg_lines = width(&c.message).div_ceil(text_w).max(1);
    let h = u16::try_from(msg_lines + 4).unwrap_or(u16::MAX);
    let r = centered(area, w, h);
    let accent = if matches!(
        c.kind,
        crate::tui::app::ConfirmKind::Delete(_) | crate::tui::app::ConfirmKind::DeleteGroup(_)
    ) {
        Color::Red
    } else {
        Color::Yellow
    };
    let inner = popup(f, r, &c.title, accent);
    let (yes, no) = if c.default_yes {
        ("[Y]es", "[n]o")
    } else {
        ("[y]es", "[N]o")
    };
    let lines = vec![
        Line::from(c.message.as_str()),
        Line::from(""),
        Line::from(vec![
            Span::styled(yes, key_style()),
            Span::raw("   "),
            Span::styled(no, key_style()),
        ]),
    ];
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), inner);
}

/// Render `[value   ]` for an input; returns the cursor x if focused.
fn input_spans(input: &TextInput, w: usize, focused: bool) -> (Vec<Span<'static>>, usize) {
    let (shown, cursor) = input.view(w);
    let pad = w.saturating_sub(width(&shown));
    let style = if focused {
        Style::new().add_modifier(Modifier::UNDERLINED)
    } else {
        Style::new().fg(Color::Gray)
    };
    (
        vec![Span::styled(format!("{shown}{}", " ".repeat(pad)), style)],
        cursor,
    )
}

fn render_new(app: &App, f: &mut Frame<'_>, area: Rect, form: &NewForm) {
    let w = 76u16.min(area.width);
    let r = centered(area, w, 11);
    let title = match &form.parent {
        Some((_, p)) => format!(
            "New child of '{}'",
            truncate(p, usize::from(w.saturating_sub(24)))
        ),
        None => "New session".to_string(),
    };
    let inner = popup(f, r, &title, Color::Green);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let label_w = 9;
    let field_w = usize::from(inner.width).saturating_sub(label_w + 1).max(1);
    let mut lines: Vec<Line<'_>> = Vec::new();
    let mut cursor: Option<(u16, u16)> = None;
    for (row, field) in NewField::ALL.iter().enumerate() {
        let focused = form.focus == *field && form.busy.is_none();
        let label_style = if focused { key_style() } else { Style::new() };
        let label = match field {
            NewField::Path => "Path",
            NewField::Title => "Title",
            NewField::Group => "Group",
            NewField::Tool => "Tool",
            NewField::Account => "Account",
            NewField::Start => "Start",
        };
        let mut spans = vec![Span::styled(format!("{label:<label_w$} "), label_style)];
        match field {
            NewField::Path | NewField::Title | NewField::Group => {
                let input = match field {
                    NewField::Path => &form.path,
                    NewField::Title => &form.title,
                    _ => &form.group,
                };
                let (s, c) = input_spans(input, field_w, focused);
                spans.extend(s);
                if focused {
                    let x = inner.x + u16::try_from(label_w + 1 + c).unwrap_or(0);
                    let y = inner.y + u16::try_from(row).unwrap_or(0);
                    cursor = Some((x, y));
                }
                if input.value().is_empty() && !focused {
                    let hint = match field {
                        NewField::Title => "directory name",
                        NewField::Group => "none",
                        _ => "",
                    };
                    spans = vec![spans[0].clone(), Span::styled(fit(hint, field_w), dim())];
                }
            }
            NewField::Tool | NewField::Account | NewField::Start => {
                let value = match field {
                    NewField::Tool => app
                        .settings
                        .tools
                        .get(form.tool)
                        .cloned()
                        .unwrap_or_default(),
                    NewField::Account => match form.account.checked_sub(1) {
                        None => match &app.settings.default_account {
                            Some(a) => format!("default ({a})"),
                            None => "default".into(),
                        },
                        Some(i) => app.settings.accounts.get(i).cloned().unwrap_or_default(),
                    },
                    _ => if form.start { "yes" } else { "no" }.to_string(),
                };
                let style = if focused {
                    Style::new().add_modifier(Modifier::BOLD)
                } else {
                    Style::new()
                };
                spans.push(Span::styled(if focused { "‹ " } else { "  " }, key_style()));
                spans.push(Span::styled(value, style));
                spans.push(Span::styled(if focused { " ›" } else { "  " }, key_style()));
            }
        }
        lines.push(Line::from(spans));
    }
    lines.push(Line::from(""));
    if let Some(e) = &form.error {
        lines.push(Line::styled(e.clone(), Style::new().fg(Color::Red)));
    } else if form.busy.is_some() {
        lines.push(Line::styled("creating…", Style::new().fg(Color::Magenta)));
    } else {
        lines.push(Line::from(""));
    }
    lines.push(Line::styled(
        "Tab/↑↓ field · ←→ change · Enter create · Esc cancel",
        dim(),
    ));
    f.render_widget(Paragraph::new(lines), inner);
    if let Some((x, y)) = cursor {
        if x < inner.x + inner.width && y < inner.y + inner.height {
            f.set_cursor_position(Position::new(x, y));
        }
    }
}

fn render_prompt(f: &mut Frame<'_>, area: Rect, p: &Prompt, title: &str, label: &str, hint: &str) {
    let w = 64u16.min(area.width);
    let r = centered(area, w, 6);
    let full_title = format!("{title} '{}'", p.session_title);
    let t = truncate(&full_title, usize::from(w.saturating_sub(6))).into_owned();
    let inner = popup(f, r, &t, Color::Cyan);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let label_txt = format!("{label}: ");
    let field_w = usize::from(inner.width)
        .saturating_sub(width(&label_txt))
        .max(1);
    let focused = p.busy.is_none();
    let (spans, c) = input_spans(&p.input, field_w, focused);
    let mut first = vec![Span::styled(label_txt.clone(), key_style())];
    first.extend(spans);
    let status = match (&p.error, p.busy) {
        (Some(e), _) => Line::styled(e.clone(), Style::new().fg(Color::Red)),
        (None, Some(_)) => Line::styled("saving…", Style::new().fg(Color::Magenta)),
        _ => Line::from(""),
    };
    let lines = vec![
        Line::from(first),
        status,
        Line::styled(hint.to_string(), dim()),
    ];
    f.render_widget(Paragraph::new(lines), inner);
    if focused {
        let x = inner.x + u16::try_from(width(&label_txt) + c).unwrap_or(0);
        if x < inner.x + inner.width {
            f.set_cursor_position(Position::new(x, inner.y));
        }
    }
}

#[cfg(test)]
mod tests;
