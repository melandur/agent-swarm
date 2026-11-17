//! Rendering: a pure function of [`App`] into a ratatui [`Frame`].
//!
//! The chrome is drawn with the styles of [`crate::tui::theme`] only (the
//! terminal's ANSI palette and modifiers); the pane preview keeps the
//! colours of the captured pane. Submodules: `bars` (header, filter
//! chips, section titles, footer) and `preview`.

mod bars;
mod preview;

use std::borrow::Cow;

use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph};

use crate::core::model::Status;
use crate::core::util::format_age;
use crate::tui::app::{App, Confirm, Dialog, Mode, NewField, NewForm, Prompt};
use crate::tui::input::TextInput;
use crate::tui::layout::{self, Areas};
use crate::tui::rows::{Counts, Guides, Row, status_index};
use crate::tui::text::{cells, fit, truncate, width};
use crate::tui::theme::{self, glyph, status_style};

pub use bars::recover_banner;

/// Deepest nesting level that gets its own guide column.
const MAX_GUIDE_DEPTH: usize = 6;

/// Draw the whole UI.
pub fn render(app: &App, f: &mut Frame<'_>) {
    let area = f.area();
    let a = layout::compute(area);
    bars::render_header(app, f, &a);
    bars::render_titles(app, f, &a);
    render_list(app, f, &a);
    if let Some(p) = a.preview {
        preview::render(app, f, p);
    }
    bars::render_footer(app, f, &a);
    match &app.mode {
        Mode::Help => render_help(app, f, area),
        Mode::Dialog(d) => render_dialog(app, f, area, d),
        Mode::Normal | Mode::Filter(_) => {}
    }
    send_overcounted_cells(f.buffer_mut());
    if app.settings.no_color {
        strip_colors(f.buffer_mut());
    }
}

/// ratatui lays a cluster with a halfwidth katakana sound mark ("ｶﾞ") out
/// over a cell more than a terminal draws it in (see `tui::text`). Its
/// diff never sends the cells a cluster covers, so the terminal would keep
/// showing whatever was there before (a hole in the selection bar). Diff
/// such a cluster at its terminal width instead: the extra cell is then
/// sent like any other, as a blank in the cluster's style.
fn send_overcounted_cells(buf: &mut ratatui::buffer::Buffer) {
    use crate::core::text::Cells;
    use ratatui::buffer::CellDiffOption;
    use std::num::NonZeroU16;

    let w = usize::from(buf.area.width);
    for i in 0..buf.content.len() {
        let sym = buf.content[i].symbol();
        // (the marks are 3 bytes in UTF-8: most cells are skipped at once)
        if sym.len() < 3 || !sym.contains(['\u{FF9E}', '\u{FF9F}']) {
            continue;
        }
        let (laid, drawn) = (Cells::Ratatui.width(sym), Cells::Terminal.width(sym));
        let Some(forced) = u16::try_from(drawn).ok().and_then(NonZeroU16::new) else {
            continue;
        };
        if drawn >= laid {
            continue;
        }
        let style = buf.content[i].style();
        buf.content[i].set_diff_option(CellDiffOption::ForcedWidth(forced));
        for k in drawn..laid.min(w - i % w) {
            buf.content[i + k].set_symbol(" ").set_style(style);
        }
    }
}

/// `NO_COLOR`: drop every foreground/background colour from the frame
/// (pane previews included); bold, reverse, underline etc. stay, so the
/// selection, chips and attention markers remain readable.
pub fn strip_colors(buf: &mut ratatui::buffer::Buffer) {
    for cell in buf.content.iter_mut() {
        cell.set_fg(Color::Reset);
        cell.set_bg(Color::Reset);
        cell.underline_color = Color::Reset;
    }
}

// ----- shared helpers ----------------------------------------------------------

/// Spans with their running display width.
#[derive(Default)]
struct Spans<'a> {
    spans: Vec<Span<'a>>,
    width: usize,
}

impl<'a> Spans<'a> {
    fn push(&mut self, text: impl Into<Cow<'a, str>>, style: Style) {
        let text = text.into();
        self.width += cells(&text);
        self.spans.push(Span::styled(text, style));
    }

    fn pad(&mut self, n: usize) {
        if n > 0 {
            self.push(" ".repeat(n), theme::text());
        }
    }

    fn extend(&mut self, other: Spans<'a>) {
        self.width += other.width;
        self.spans.extend(other.spans);
    }

    /// Cut to at most `max` cells (the last span that does not fit is
    /// truncated with `…`).
    fn clip(mut self, max: usize) -> Spans<'a> {
        if self.width <= max {
            return self;
        }
        let mut used = 0;
        let mut out = Vec::with_capacity(self.spans.len());
        for s in self.spans.drain(..) {
            let w = cells(&s.content);
            if used + w <= max {
                used += w;
                out.push(s);
                continue;
            }
            let t = truncate(&s.content, max - used).into_owned();
            used += width(&t);
            out.push(Span::styled(t, s.style));
            break;
        }
        Spans {
            spans: out,
            width: used,
        }
    }

    fn line(self) -> Line<'a> {
        Line::from(self.spans)
    }
}

/// Compact per-status badges ("◐1 ●2") for the statuses in `only`.
fn badges(counts: &Counts, only: &[Status]) -> Spans<'static> {
    let mut out = Spans::default();
    for st in only {
        let n = counts[status_index(*st)];
        if n > 0 {
            if out.width > 0 {
                out.push(" ", theme::text());
            }
            out.push(format!("{}{n}", glyph(*st)), status_style(*st));
        }
    }
    out
}

/// Statuses shown as badges on group rows: the ones that want attention
/// or are busy.
const BADGES: [Status; 4] = [
    Status::Waiting,
    Status::Error,
    Status::Running,
    Status::Starting,
];

/// A status as glyph and word: the glyph in the status colour, the word in
/// the default colour (coloured words are hard to read on light themes),
/// bold when the status wants the user.
fn push_status(out: &mut Spans<'static>, st: Status) {
    out.push(glyph(st), status_style(st));
    out.push(format!(" {st}"), word_style(st));
}

/// Words about a status: default colour, bold when it wants the user.
fn word_style(st: Status) -> Style {
    if theme::needs_attention(st) {
        theme::text().add_modifier(Modifier::BOLD)
    } else {
        theme::text()
    }
}

/// A warning: the sign in the warning colour, the words bold in the
/// default colour (readable on light and dark themes).
fn push_warning(out: &mut Spans<'static>, text: &str) {
    let rest = text.strip_prefix("⚠ ").unwrap_or(text);
    out.push("⚠ ", theme::warn());
    out.push(rest.to_string(), theme::text().add_modifier(Modifier::BOLD));
}

/// Word-wrap `lines` to at most `w` cells each (with the styles kept).
///
/// Used instead of ratatui's `Wrap`: its word wrapper can emit a line wider
/// than the area (a word broken across lines grows past the width when
/// the next grapheme is wide), and the paragraph then writes past its area:
/// over its neighbours, or out of the buffer at the screen's edge (a
/// panic). Here no line exceeds `w`: a word longer than a line is broken
/// between clusters, a cluster wider than `w` is dropped, whitespace at a
/// break is dropped. Leading whitespace of an input line is kept (help
/// columns). Every input line gives at least one output line.
fn wrap(lines: &[Line<'_>], w: usize) -> Vec<Line<'static>> {
    use unicode_segmentation::UnicodeSegmentation;

    /// A visible cluster: the input span it is from, its text, style and
    /// width.
    type Cluster<'a> = (usize, &'a str, Style, usize);

    /// One output line being filled: spans and their width. Clusters join
    /// a span only when they are from the same input span (two clusters
    /// from different spans could join into one, wider cluster).
    #[derive(Default)]
    struct Out {
        spans: Vec<(usize, String, Style)>,
        width: usize,
    }
    impl Out {
        fn push(&mut self, &(from, g, style, gw): &Cluster<'_>) {
            match self.spans.last_mut() {
                Some((f, s, _)) if *f == from => s.push_str(g),
                _ => self.spans.push((from, g.to_string(), style)),
            }
            self.width += gw;
        }
        fn line(&mut self) -> Line<'static> {
            let spans: Vec<Span<'static>> = std::mem::take(&mut self.spans)
                .into_iter()
                .map(|(_, s, st)| Span::styled(s, st))
                .collect();
            self.width = 0;
            Line::from(spans)
        }
    }

    let mut out = Vec::with_capacity(lines.len());
    for line in lines {
        let clusters: Vec<Cluster<'_>> = line
            .spans
            .iter()
            .enumerate()
            .flat_map(|(from, s)| {
                let style = line.style.patch(s.style);
                s.content
                    .graphemes(true)
                    .filter(|g| !g.contains(char::is_control))
                    .map(move |g| (from, g, style, width(g)))
            })
            .collect();
        let is_space = |c: &Cluster<'_>| c.1.chars().all(char::is_whitespace);
        let mut cur = Out::default();
        let mut i = 0;
        // Leading whitespace (indentation) is kept as far as it fits.
        while let Some(c) = clusters.get(i).filter(|c| is_space(c)) {
            if cur.width + c.3 <= w {
                cur.push(c);
            }
            i += 1;
        }
        let mut has_word = false;
        while i < clusters.len() {
            // the whitespace before the next word, and the word
            let space_start = i;
            while clusters.get(i).is_some_and(is_space) {
                i += 1;
            }
            let word_start = i;
            while clusters.get(i).is_some_and(|c| !is_space(c)) {
                i += 1;
            }
            let (space, word) = (&clusters[space_start..word_start], &clusters[word_start..i]);
            if word.is_empty() {
                break; // trailing whitespace
            }
            let sw: usize = space.iter().map(|c| c.3).sum();
            let ww: usize = word.iter().map(|c| c.3).sum();
            if !has_word {
                if cur.width + ww > w {
                    cur = Out::default(); // no room for the indentation
                }
            } else if cur.spans.is_empty() {
                // a fresh line after a break: no separator
            } else if cur.width + sw + ww <= w {
                space.iter().for_each(|c| cur.push(c));
            } else {
                out.push(cur.line());
            }
            for c in word {
                if c.3 > w {
                    continue;
                }
                if cur.width + c.3 > w {
                    out.push(cur.line());
                }
                cur.push(c);
            }
            has_word = true;
        }
        out.push(cur.line());
    }
    out
}

/// "2m ago" for a timestamp.
fn ago(t: i64, now: i64) -> String {
    format!("{} ago", format_age(t, now))
}

/// A status detail in words ("turn-complete" → "turn complete").
fn pretty_detail(d: &str) -> String {
    d.replace(['_', '-'], " ")
}

// ----- list ------------------------------------------------------------------

/// First visible row: the app's scroll, corrected so the selection is
/// visible even if the frame size and the app's idea of it disagree.
fn list_scroll(app: &App, h: usize) -> usize {
    let mut scroll = app.scroll.min(app.rows.len().saturating_sub(1));
    if app.selected < scroll {
        scroll = app.selected;
    } else if h > 0 && app.selected >= scroll + h {
        scroll = app.selected + 1 - h;
    }
    scroll
}

fn render_list(app: &App, f: &mut Frame<'_>, a: &Areas) {
    let inner = a.list_inner;
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let w = usize::from(inner.width);
    let h = usize::from(inner.height);
    if app.rows.is_empty() {
        render_list_empty(app, f, inner);
        return;
    }
    let scroll = list_scroll(app, h);
    let headers = matches!(app.rows.first(), Some(Row::Group { .. }));
    let ctx = RowCtx {
        w,
        headers,
        guide_w: match w {
            30.. => 3,
            16.. => 2,
            _ => 0,
        },
    };
    let lines: Vec<Line<'_>> = app
        .rows
        .iter()
        .enumerate()
        .skip(scroll)
        .take(h)
        .map(|(i, r)| row_line(app, r, i == app.selected, &ctx))
        .collect();
    f.render_widget(Paragraph::new(lines), inner);
}

fn render_list_empty(app: &App, f: &mut Frame<'_>, inner: Rect) {
    let press_n = || {
        Line::from(vec![
            Span::raw("Press "),
            Span::styled("n", theme::key()),
            Span::raw(" to create one."),
        ])
    };
    let msg = if !app.loaded {
        vec![Line::styled("loading…", theme::secondary())]
    } else if app.sessions.is_empty() && app.settings.scope_group.is_some() {
        vec![
            Line::from(format!(
                "No sessions in group '{}'.",
                app.settings.scope_group.as_deref().unwrap_or("")
            )),
            Line::from(""),
            press_n(),
        ]
    } else if app.sessions.is_empty() {
        vec![Line::from("No sessions yet."), Line::from(""), press_n()]
    } else {
        vec![
            Line::from("Nothing matches the filter."),
            Line::from(vec![
                Span::styled("Esc", theme::key()),
                Span::raw(" clears it."),
            ]),
        ]
    };
    // One column of padding, like the rows' selection gutter.
    let r = if inner.width > 2 {
        Rect {
            x: inner.x + 1,
            width: inner.width - 1,
            ..inner
        }
    } else {
        inner
    };
    f.render_widget(Paragraph::new(wrap(&msg, usize::from(r.width))), r);
}

/// What every row of one frame shares.
struct RowCtx {
    w: usize,
    /// The list has group headers (sessions hang off them as a tree).
    headers: bool,
    /// Cells per tree level (0: no guides, the list is too narrow).
    guide_w: usize,
}

/// The tree guides before a session's glyph: a rail or a blank per
/// ancestor level, then `├─` or `└─`.
fn guide_text(depth: usize, g: Guides, ctx: &RowCtx) -> String {
    let first = usize::from(!ctx.headers);
    if ctx.guide_w == 0 || depth < first {
        return String::new();
    }
    let (rail, blank, tee, elbow) = if ctx.guide_w == 3 {
        ("│  ", "   ", "├─ ", "└─ ")
    } else {
        ("│ ", "  ", "├ ", "└ ")
    };
    let shown = depth.min(MAX_GUIDE_DEPTH);
    let mut s = String::with_capacity((shown + 1) * 9);
    for d in first..shown {
        s.push_str(if g.rail(d) { rail } else { blank });
    }
    s.push_str(if g.last { elbow } else { tee });
    s
}

/// One list row: a gutter with the selection marker, the structure
/// (expander or tree guides and status glyph, never highlighted so the
/// glyph keeps its colour) and the content, which the selection turns
/// into a reverse-video bar up to the right edge.
fn row_line<'a>(app: &'a App, row: &'a Row, selected: bool, ctx: &RowCtx) -> Line<'a> {
    let w = ctx.w;
    let mut head = Spans::default();
    head.push(
        if selected { "›" } else { " " },
        if selected {
            theme::marker()
        } else {
            theme::text()
        },
    );
    let mut body = Spans::default();
    match row {
        Row::Group {
            name,
            collapsed,
            total,
            counts,
        } => {
            head.push(if *collapsed { "▸ " } else { "▾ " }, theme::heading());
            let right = badges(counts, &BADGES);
            let count = format!(" ({total})");
            let fixed = head.width + width(&count) + 1;
            let show_right = right.width > 0 && w >= fixed + right.width + 1 + 4;
            let name_w = w.saturating_sub(fixed + if show_right { right.width + 1 } else { 0 });
            let (label, style) = match name {
                Some(n) => (n.as_str(), theme::heading()),
                None => (
                    "(ungrouped)",
                    theme::heading().add_modifier(Modifier::ITALIC),
                ),
            };
            let label = truncate(label, name_w);
            let pad = name_w.saturating_sub(width(&label));
            body.push(label, style);
            body.push(count, theme::text());
            body.pad(pad);
            if show_right {
                body.push(" ", theme::text());
                body.extend(right);
            }
        }
        Row::Session {
            index,
            depth,
            guides,
        } => {
            let Some(s) = app.sessions.get(*index) else {
                return head.line();
            };
            let guide = guide_text(*depth, *guides, ctx);
            if !guide.is_empty() {
                head.push(guide, theme::muted());
            } else if ctx.guide_w == 0 && *depth > 0 {
                // Too narrow for guides: a plain indent per level.
                head.pad((*depth).min(3));
            }
            head.push(glyph(s.status), status_style(s.status));
            head.push(" ", theme::text());
            // Right column: pending action, archived, or tool and age.
            let mut right = Spans::default();
            match app.pending.get(&s.id) {
                Some(p) => right.push(format!("{p}…"), theme::busy()),
                None if s.archived_at.is_some() && w >= 22 => {
                    right.push("archived", theme::text().add_modifier(Modifier::ITALIC));
                }
                None if w >= 24 => {
                    if w >= 40 {
                        let tool = s.tool.as_str();
                        right.push(fit(tool, 6), Style::new().fg(theme::tool_color(tool)));
                        right.push(" ", theme::text());
                    }
                    let age = format_age(app.activity_ms(s), app.now.wall_ms);
                    right.push(format!("{age:>3}"), theme::text());
                }
                None => {}
            }
            let right_w = if right.width > 0 { right.width + 2 } else { 0 };
            let title_w = w.saturating_sub(head.width + right_w);
            let mut title_style = word_style(s.status);
            if s.archived_at.is_some() {
                title_style = title_style.add_modifier(Modifier::ITALIC);
            }
            let title = truncate(&s.title, title_w);
            let mut used = width(&title);
            body.push(title, title_style);
            // The detail (why it waits, how it died) where there is room
            // for it, or at least for a useful part of it.
            let room = title_w.saturating_sub(used + 2);
            if room >= 6 {
                if let Some(d) = row_detail(app, s).filter(|d| room >= width(d).min(14)) {
                    let d = truncate(&d, room).into_owned();
                    used += 2 + width(&d);
                    body.push("  ", theme::text());
                    body.push(d, theme::secondary());
                }
            }
            body.pad(title_w.saturating_sub(used));
            if right.width > 0 {
                body.push(" ", theme::text());
                body.extend(right);
                body.push(" ", theme::text());
            }
        }
    }
    // Pad to the full width so the selection bar reaches the edge.
    body.pad(w.saturating_sub(head.width + body.width));
    let mut spans = head.spans;
    if selected {
        spans.extend(
            body.spans
                .into_iter()
                .map(|s| Span::styled(s.content, theme::in_bar(s.style))),
        );
    } else {
        spans.extend(body.spans);
    }
    Line::from(spans)
}

/// Secondary words after a title: why a session waits or failed, how a
/// stopped one died (only when that was not a clean exit).
fn row_detail(app: &App, s: &crate::core::model::Session) -> Option<String> {
    match s.status {
        Status::Waiting | Status::Error => {
            if let Some(d) = &s.status_detail {
                return Some(pretty_detail(d));
            }
            app.last_death(s).map(|d| d.short_label())
        }
        Status::Stopped => app
            .last_death(s)
            .filter(|d| !d.cause.is_clean())
            .map(|d| d.short_label()),
        Status::Starting | Status::Running | Status::Idle => None,
    }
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
    // A wide character just left of the popup reaches into it: blank it.
    // Its second half would cover the left border on screen (ratatui's
    // diff never sends the cell a wide character covers).
    let buf = f.buffer_mut();
    for y in r.top()..r.bottom() {
        for dx in 1..=2u16 {
            let Some(cell) = r.x.checked_sub(dx).and_then(|x| buf.cell_mut((x, y))) else {
                break;
            };
            if width(cell.symbol()) > usize::from(dx) {
                cell.set_symbol(" ");
            }
        }
    }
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
        ("j k ↓ ↑ ^n ^p", "move"),
        ("g G Home End", "top / bottom"),
        ("PgUp PgDn ^u ^d", "page up / down"),
        ("h l ← →", "collapse / expand group"),
        ("Space", "toggle group"),
        ("Enter", "attach (offers to start a stopped session)"),
        ("n", "new session"),
        ("c", "new child of the selected session"),
        ("s x r", "start / stop / restart"),
        ("d Del", "delete session or group (asks first)"),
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
                Span::styled(format!("{k:>16}  "), theme::key()),
                Span::raw(*d),
            ])
        })
        .collect();
    lines.push(Line::from(""));
    lines.push(Line::from(format!(
        "Detach from an attached session with {}. Any key closes this help.",
        app.settings.detach_key
    )));
    // Sized for the lines as wrapped to the popup's inner width.
    let w = 74u16.min(area.width);
    let lines = wrap(&lines, usize::from(w.saturating_sub(2)));
    let h = u16::try_from(lines.len() + 2).unwrap_or(u16::MAX);
    let r = centered(area, w, h);
    let inner = popup(f, r, "keys", theme::ACCENT);
    f.render_widget(Paragraph::new(lines), inner);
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

/// A question with `[y]es`/`[N]o`: the message wraps inside the borders,
/// the buttons keep a fixed bottom row (below a blank one) however long
/// the message is; a message too long for the screen is cut instead.
fn render_confirm(f: &mut Frame<'_>, area: Rect, c: &Confirm) {
    let w = 60u16.min(area.width);
    let msg = wrap(
        &[Line::from(c.message.as_str())],
        usize::from(w.saturating_sub(2)),
    );
    let h = u16::try_from(msg.len() + 4).unwrap_or(u16::MAX);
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
    if inner.height == 0 {
        return;
    }
    let (yes, no) = if c.default_yes {
        ("[Y]es", "[n]o")
    } else {
        ("[y]es", "[N]o")
    };
    let buttons = Rect {
        y: inner.y + inner.height - 1,
        height: 1,
        ..inner
    };
    let text = Rect {
        height: inner.height.saturating_sub(2),
        ..inner
    };
    f.render_widget(Paragraph::new(msg), text);
    f.render_widget(
        Paragraph::new(Line::from(vec![
            Span::styled(yes, theme::key()),
            Span::raw("   "),
            Span::styled(no, theme::key()),
        ])),
        buttons,
    );
}

/// Render `[value   ]` for an input; returns the cursor x if focused.
fn input_spans(input: &TextInput, w: usize, focused: bool) -> (Vec<Span<'static>>, usize) {
    let (shown, cursor) = input.view(w);
    let pad = w.saturating_sub(width(&shown));
    let style = if focused {
        Style::new().add_modifier(Modifier::UNDERLINED)
    } else {
        theme::text()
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
        let label_style = if focused { theme::key() } else { theme::text() };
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
                    spans = vec![
                        spans[0].clone(),
                        Span::styled(fit(hint, field_w), theme::secondary()),
                    ];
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
                    theme::text()
                };
                spans.push(Span::styled(
                    if focused { "‹ " } else { "  " },
                    theme::key(),
                ));
                spans.push(Span::styled(value, style));
                spans.push(Span::styled(
                    if focused { " ›" } else { "  " },
                    theme::key(),
                ));
            }
        }
        lines.push(Line::from(spans));
    }
    lines.push(Line::from(""));
    if let Some(e) = &form.error {
        lines.push(Line::styled(e.clone(), Style::new().fg(Color::Red)));
    } else if form.busy.is_some() {
        lines.push(Line::styled("creating…", theme::busy()));
    } else {
        lines.push(Line::from(""));
    }
    lines.push(Line::styled(
        "Tab/↑↓ field · ←→ change · Enter create · Esc cancel",
        theme::secondary(),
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
    let inner = popup(f, r, &t, theme::ACCENT);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let label_txt = format!("{label}: ");
    let field_w = usize::from(inner.width)
        .saturating_sub(width(&label_txt))
        .max(1);
    let focused = p.busy.is_none();
    let (spans, c) = input_spans(&p.input, field_w, focused);
    let mut first = vec![Span::styled(label_txt.clone(), theme::key())];
    first.extend(spans);
    let status = match (&p.error, p.busy) {
        (Some(e), _) => Line::styled(e.clone(), Style::new().fg(Color::Red)),
        (None, Some(_)) => Line::styled("saving…", theme::busy()),
        _ => Line::from(""),
    };
    let lines = vec![
        Line::from(first),
        status,
        Line::styled(hint.to_string(), theme::secondary()),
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
