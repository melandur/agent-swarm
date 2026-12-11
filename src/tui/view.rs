//! Rendering: a pure function of [`App`] into a ratatui [`Frame`].
//!
//! The chrome is drawn with the styles of [`crate::tui::theme`] only (the
//! palette of the configured theme); the pane preview keeps the colours of
//! the captured pane. Submodules: `bars` (header, filter
//! chips, section titles, footer), `preview` and `keys` (the keybinding
//! screen). Every key a hint shows comes from the app's keymap: an unbound
//! action's hint is left out.

mod bars;
mod hosts;
mod keys;
mod notify;
mod preview;

use std::borrow::Cow;

use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph};

use crate::core::model::Status;
use crate::core::util::format_age;
use crate::tui::app::{
    App, Confirm, Dialog, ForkField, ForkForm, GroupPicker, HostId, MachineField, Mode, NewField,
    NewForm, Prompt,
};
use crate::tui::input::TextInput;
use crate::tui::keys::Cmd;
use crate::tui::layout::{self, Areas};
use crate::tui::rows::{self, Counts, Guides, Row, status_index};
use crate::tui::text::{cells, fit, truncate, width};
use crate::tui::theme::{self, Popup, Theme, glyph, status_style};

pub use bars::recover_banner;
pub use notify::value_text as notify_value_text;

/// Deepest nesting level that gets its own guide column.
const MAX_GUIDE_DEPTH: usize = 6;

/// Widest tool name in a list row (a longer one is truncated).
const TOOL_W: usize = 8;

/// Draw the whole UI.
pub fn render(app: &App, f: &mut Frame<'_>) {
    // NO_COLOR draws with the terminal theme (reverse video, nothing
    // filled), then drops its colours.
    let _palette = theme::apply(if app.settings.no_color {
        Theme::Terminal
    } else {
        app.settings.theme
    });
    let area = f.area();
    f.buffer_mut().set_style(area, theme::base());
    let a = layout::compute(area);
    bars::render_header(app, f, &a);
    bars::render_titles(app, f, &a);
    render_list(app, f, &a);
    if let Some(p) = a.preview {
        preview::render(app, f, p);
    }
    bars::render_footer(app, f, &a);
    match &app.mode {
        Mode::Keys(v) => {
            dim_backdrop(f.buffer_mut());
            keys::render(app, f, area, v);
        }
        Mode::Notify(v) => {
            dim_backdrop(f.buffer_mut());
            notify::render(app, f, area, v);
        }
        Mode::Dialog(d) => {
            dim_backdrop(f.buffer_mut());
            render_dialog(app, f, area, d);
        }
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
        self.pad_styled(n, theme::text());
    }

    fn pad_styled(&mut self, n: usize, style: Style) {
        if n > 0 {
            self.push(" ".repeat(n), style);
        }
    }

    fn extend(&mut self, other: Spans<'a>) {
        self.width += other.width;
        self.spans.extend(other.spans);
    }

    /// Cut to at most `max` cells (the last span that does not fit is
    /// truncated with `…`). A cut never leaves a status glyph against the
    /// `…` ("■…": a glyph without its count or word says nothing, and one
    /// drawn from a fallback font can be wider than its cell, over the next
    /// one): the glyph goes too.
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
            let mut t = truncate(&s.content, max - used).into_owned();
            if let Some(cut) = t.strip_suffix('…') {
                if let Some(i) = trailing_glyph(cut) {
                    // the glyph in the span that is cut
                    t = format!("{}…", &cut[..i]);
                } else if let (true, Some(prev)) = (cut.is_empty(), out.last_mut()) {
                    // the glyph ending the span before
                    if let Some(i) = trailing_glyph(&prev.content) {
                        let keep = prev.content[..i].to_string();
                        used -= cells(&prev.content) - cells(&keep);
                        if keep.is_empty() {
                            out.pop();
                        } else {
                            prev.content = keep.into();
                        }
                    }
                }
            }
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

/// The byte where the status glyph at the end of `s` starts, if `s` ends
/// with one.
fn trailing_glyph(s: &str) -> Option<usize> {
    Status::ALL
        .iter()
        .map(|st| glyph(*st))
        .find(|g| s.ends_with(g))
        .map(|g| s.len() - g.len())
}

/// Compact per-status badges ("◉ 1 ● 2", a cell between glyph and count
/// as everywhere) for the statuses in `only`.
fn badges(counts: &Counts, only: &[Status]) -> Spans<'static> {
    let mut out = Spans::default();
    for st in only {
        let n = counts[status_index(*st)];
        if n > 0 {
            if out.width > 0 {
                out.push(" ", theme::text());
            }
            out.push(format!("{} {n}", glyph(*st)), theme::status_count(*st));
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

/// Statuses shown as badges on machine rows: every one, the ones that want
/// attention first.
const HOST_BADGES: [Status; 6] = [
    Status::Waiting,
    Status::Error,
    Status::Running,
    Status::Starting,
    Status::Idle,
    Status::Stopped,
];

/// Cells a group or session row is indented by under a machine row.
const HOST_INDENT: usize = 2;

/// A status as glyph and word: the glyph in the status colour (bold with
/// the word), the word in `word` (a theme style for status words: the
/// default colour in the terminal theme, coloured words are hard to read
/// on light themes).
fn push_status(out: &mut Spans<'static>, st: Status, word: Style) {
    let bold = word.add_modifier & Modifier::BOLD;
    out.push(glyph(st), theme::status_glyph(st).add_modifier(bold));
    out.push(format!(" {st}"), word);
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

/// `style` for a row shown from what was known before: faint, keeping
/// bold and italic.
fn dimmed_style(style: Style) -> Style {
    let keep = style.add_modifier & (Modifier::BOLD | Modifier::ITALIC);
    theme::faint().add_modifier(keep)
}

/// A machine row's text after its expander: the name, its state in words,
/// its counts. As the width shrinks the counts go first, then the state's
/// extras, then the state; the name stays longest.
fn host_row_body(
    app: &App,
    body: &mut Spans<'_>,
    host: &HostId,
    link: &crate::tui::app::Link,
    dimmed: bool,
    counts: &Counts,
    w: usize,
) {
    // (a cell stays free at the end, as on group rows and this machine's
    // row: the counts of every row end in one column)
    let w = w.saturating_sub(1);
    let words = hosts::state_words(app, link, dimmed);
    let mut right = badges(counts, &HOST_BADGES);
    if dimmed {
        right.spans = right
            .spans
            .into_iter()
            .map(|sp| Span::styled(sp.content, dimmed_style(sp.style)))
            .collect();
    }
    let name = host.label();
    let name_w = width(name);
    let fits = |state: usize, right: usize| {
        name_w + 2 + state + if right > 0 { 2 + right } else { 0 } <= w
    };
    // The counts go first, then the state's extras, then the state.
    let full = words.first().map_or(0, |s| s.width);
    let (state, show_right) = if right.width > 0 && fits(full, right.width) {
        (words.into_iter().next(), true)
    } else {
        (words.into_iter().find(|s| fits(s.width, 0)), false)
    };
    let label = truncate(name, w);
    let mut used = width(&label);
    body.push(label.into_owned(), theme::heading());
    if let Some(st) = state {
        body.push("  ", theme::text());
        used += 2 + st.width;
        body.extend(st);
    }
    if show_right {
        body.pad(w.saturating_sub(used + right.width));
        body.extend(right);
    }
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
    } else if h > 0 {
        scroll = scroll.max(rows::top_for(&app.rows, app.selected, h));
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
    let hosts = matches!(app.rows.first(), Some(Row::Host { .. }));
    // (under a machine row every session hangs off a header)
    let headers = hosts || matches!(app.rows.first(), Some(Row::Group { .. }));
    let ctx = RowCtx {
        w,
        hosts,
        headers,
        guide_w: match w {
            30.. => 3,
            16.. => 2,
            _ => 0,
        },
    };
    let mut lines: Vec<Line<'_>> = Vec::with_capacity(h);
    for (i, r) in app.rows.iter().enumerate().skip(scroll) {
        // (a blank line between machines, but none at the top)
        if i > scroll && rows::gap_above(&app.rows, i) {
            lines.push(Line::default());
        }
        if lines.len() >= h {
            break;
        }
        lines.push(row_line(app, r, i == app.selected, &ctx));
    }
    f.render_widget(Paragraph::new(lines), inner);
}

fn render_list_empty(app: &App, f: &mut Frame<'_>, inner: Rect) {
    // "Press n to create one." (when `new` has a key)
    let press_new = || {
        app.keymap.label(Cmd::New).map(|k| {
            Line::from(vec![
                Span::raw("Press "),
                Span::styled(k, theme::key()),
                Span::raw(" to create one."),
            ])
        })
    };
    let none = app.listed_sessions().next().is_none();
    let mut msg = if !app.local.loaded {
        vec![Line::styled("loading…", theme::hint())]
    } else if none && app.settings.scope_group.is_some() {
        vec![Line::from(format!(
            "No sessions in group '{}'.",
            app.settings.scope_group.as_deref().unwrap_or("")
        ))]
    } else if none {
        vec![Line::from("No sessions yet.")]
    } else {
        let mut v = vec![Line::from("Nothing matches the filter.")];
        if let Some(k) = app.keymap.label(Cmd::ClearFilters) {
            v.push(Line::from(vec![
                Span::styled(k, theme::key()),
                Span::raw(" clears it."),
            ]));
        }
        v
    };
    if app.local.loaded && none {
        if let Some(l) = press_new() {
            msg.push(Line::from(""));
            msg.push(l);
        }
    }
    // One column of padding, like the rows' gutter.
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
    /// The list has machine rows (groups and sessions are indented under
    /// them).
    hosts: bool,
    /// The list has group or machine headers (sessions hang off them as a
    /// tree).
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

/// One list row: a blank gutter, the structure (expander or tree guides
/// and status glyph, never highlighted so the glyph keeps its colour) and
/// the content, which the selection turns into a bar up to the right edge
/// (no marker in the gutter: the bar alone shows the selection).
fn row_line<'a>(app: &'a App, row: &'a Row, selected: bool, ctx: &RowCtx) -> Line<'a> {
    let w = ctx.w;
    let mut head = Spans::default();
    head.push(" ", theme::text());
    if ctx.hosts && !matches!(row, Row::Host { .. }) {
        head.pad(HOST_INDENT);
    }
    let mut body = Spans::default();
    match row {
        Row::Host {
            host,
            collapsed,
            total,
            counts,
        } => {
            head.push(if *collapsed { "▸ " } else { "▾ " }, theme::expander());
            if let Some((w_, link)) = app
                .world(host)
                .and_then(|x| x.link.as_ref().map(|l| (x, l)))
            {
                let dimmed = w_.dimmed();
                host_row_body(
                    app,
                    &mut body,
                    host,
                    link,
                    dimmed,
                    counts,
                    w.saturating_sub(head.width),
                );
            } else {
                let right = badges(counts, &HOST_BADGES);
                let fixed = head.width + 1;
                let show_right = right.width > 0 && w >= fixed + right.width + 1 + 4;
                let name_w = w.saturating_sub(fixed + if show_right { right.width + 1 } else { 0 });
                let label = truncate(app.label(host), name_w);
                let mut used = width(&label);
                body.push(label, theme::heading());
                if *total == 0 && !show_right && name_w >= used + 14 {
                    used += 13;
                    body.push("  no sessions", theme::secondary());
                }
                body.pad(name_w.saturating_sub(used));
                if show_right {
                    body.push(" ", theme::text());
                    body.extend(right);
                }
            }
        }
        Row::Group {
            name,
            collapsed,
            total,
            counts,
            ..
        } => {
            head.push(if *collapsed { "▸ " } else { "▾ " }, theme::expander());
            let right = badges(counts, &BADGES);
            let count = format!(" ({total})");
            let fixed = head.width + width(&count) + 1;
            let show_right = right.width > 0 && w >= fixed + right.width + 1 + 4;
            let name_w = w.saturating_sub(fixed + if show_right { right.width + 1 } else { 0 });
            let (label, style) = match name {
                Some(n) => (n.as_str(), theme::section()),
                None => (
                    "(ungrouped)",
                    theme::section().add_modifier(Modifier::ITALIC),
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
            host,
            depth,
            guides,
            ..
        } => {
            let Some(s) = app.row_session(row) else {
                return head.line();
            };
            let guide = guide_text(*depth, *guides, ctx);
            if !guide.is_empty() {
                head.push(guide, theme::guide());
            } else if ctx.guide_w == 0 && *depth > 0 {
                // Too narrow for guides: a plain indent per level.
                head.pad((*depth).min(3));
            }
            head.push(glyph(s.status), status_style(s.status));
            head.push(" ", theme::text());
            // Right column, at the row's end: pending action, archived, or
            // the tool (the title gives way to it down to a few cells).
            let mut right = Spans::default();
            match app.pending_of(host, &s.id) {
                Some(p) => right.push(format!("{p}…"), theme::busy()),
                None if s.archived_at.is_some() && w >= 22 => {
                    right.push("archived", theme::text().add_modifier(Modifier::ITALIC));
                }
                None if w >= 24 => {
                    let tool = s.tool.as_str();
                    right.push(truncate(tool, TOOL_W).into_owned(), theme::tool(tool));
                }
                None => {}
            }
            let right_w = if right.width > 0 { right.width + 2 } else { 0 };
            let title_w = w.saturating_sub(head.width + right_w);
            let mut title_style = theme::session_title(s.status);
            if s.archived_at.is_some() {
                title_style = title_style.add_modifier(Modifier::ITALIC);
            }
            if selected {
                // agent-deck's selection bar draws the title bold
                title_style = title_style.add_modifier(Modifier::BOLD);
            }
            let title = truncate(&s.title, title_w);
            let mut used = width(&title);
            body.push(title, title_style);
            // The detail (why it waits, how it died) where there is room
            // for it, or at least for a useful part of it.
            let room = title_w.saturating_sub(used + 2);
            if room >= 6 {
                if let Some(d) = row_detail(app, host, s).filter(|d| room >= width(d).min(14)) {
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
    // The rows of a machine shown from what was known before: dimmed.
    if !matches!(row, Row::Host { .. }) && app.world(row.host()).is_some_and(|x| x.dimmed()) {
        let dim = |sp: Span<'a>| Span::styled(sp.content, dimmed_style(sp.style));
        head.spans = head.spans.into_iter().map(dim).collect();
        body.spans = body.spans.into_iter().map(dim).collect();
    }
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
/// stopped one died (only when that was not a clean exit), what background
/// work keeps a session running after its turn ended.
fn row_detail(app: &App, host: &HostId, s: &crate::core::model::Session) -> Option<String> {
    match s.status {
        Status::Waiting | Status::Error => {
            if let Some(d) = &s.status_detail {
                return Some(pretty_detail(d));
            }
            app.last_death(host, s).map(|d| d.short_label())
        }
        Status::Stopped => app
            .last_death(host, s)
            .filter(|d| !d.cause.is_clean())
            .map(|d| d.short_label()),
        // its turn ended; background work keeps it busy
        Status::Running => s
            .status_detail
            .as_deref()
            .filter(|d| crate::core::hook::is_background_detail(Some(d)))
            .map(pretty_detail),
        Status::Starting | Status::Idle => None,
    }
}

// ----- overlays --------------------------------------------------------------

/// Behind an open popup the whole screen (pane previews included) is drawn
/// in the backdrop style only: no colours of its own, no bold, so the
/// popup is the one layer in full colour.
fn dim_backdrop(buf: &mut ratatui::buffer::Buffer) {
    let b = theme::backdrop();
    for cell in buf.content.iter_mut() {
        cell.fg = b.fg.unwrap_or(Color::Reset);
        cell.bg = b.bg.unwrap_or(Color::Reset);
        cell.underline_color = Color::Reset;
        cell.modifier = b.add_modifier;
    }
}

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

/// Columns of padding inside a popup's border on each side (none when the
/// popup is narrow).
fn hpad(w: u16) -> u16 {
    u16::from(w >= 20)
}

/// The content width of a popup `w` wide (borders and padding off).
fn popup_inner_width(w: u16) -> u16 {
    w.saturating_sub(2 + 2 * hpad(w))
}

/// A popup at most `w` wide for `rows` rows of content, centred in
/// `area`: framed in the kind's colour with one cell of padding inside the
/// frame (vertical padding only when the area has the rows for it).
/// Returns the content area.
fn popup_for(
    f: &mut Frame<'_>,
    area: Rect,
    (w, rows): (u16, u16),
    title: &str,
    kind: Popup,
) -> Rect {
    let w = w.min(area.width);
    let vpad = u16::from(area.height >= rows.saturating_add(4));
    let h = rows.saturating_add(2 + 2 * vpad).min(area.height);
    let inner = popup(f, centered(area, w, h), title, kind);
    let hp = hpad(w).min(inner.width / 2);
    let vp = vpad.min(inner.height / 2);
    Rect {
        x: inner.x + hp,
        y: inner.y + vp,
        width: inner.width - 2 * hp,
        height: inner.height - 2 * vp,
    }
}

/// The frame of a popup at `r` (on the dimmed screen, see
/// [`dim_backdrop`]): a thick border in the kind's colour with the title
/// in it, filled with the popup surface. Returns the area inside the
/// border.
fn popup(f: &mut Frame<'_>, r: Rect, title: &str, kind: Popup) -> Rect {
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
        .border_type(BorderType::Thick)
        .style(theme::popup())
        .border_style(theme::popup_border(kind))
        .title(Line::styled(format!(" {title} "), theme::popup_title(kind)));
    let inner = block.inner(r);
    f.render_widget(block, r);
    inner
}

fn render_dialog(app: &App, f: &mut Frame<'_>, area: Rect, d: &Dialog) {
    match d {
        Dialog::Confirm(c) => render_confirm(f, area, c),
        Dialog::New(form) => render_new(app, f, area, form),
        Dialog::Fork(form) => render_fork(f, area, form),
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
        Dialog::RenameGroup(p) => render_prompt(
            f,
            area,
            p,
            "Rename group",
            "name",
            "Enter save · Esc cancel",
        ),
        // (titled without "on <machine>": the machine is what is renamed)
        Dialog::RenameMachine(p) => render_prompt(
            f,
            area,
            &Prompt {
                host: HostId::Local,
                ..p.clone()
            },
            "Rename machine",
            "name",
            "Enter save · Esc cancel",
        ),
        Dialog::Groups(p) => render_picker(f, area, p),
    }
}

/// One line of the group picker: the tick, the name, its counts.
fn picker_line(p: &GroupPicker, i: usize, w: usize) -> Line<'static> {
    let selected = i == p.selected;
    let mut s = Spans::default();
    s.push(if selected { theme::MARKER } else { " " }, theme::marker());
    s.push(" ", theme::text());
    s.push(
        if p.ticked(i) { "[x] " } else { "[ ] " },
        if selected {
            theme::key()
        } else {
            theme::secondary()
        },
    );
    let (name, note, style) = match i.checked_sub(1).and_then(|j| p.lines.get(j)) {
        None => (
            "all groups, also new ones".to_string(),
            String::new(),
            theme::text(),
        ),
        Some(l) => {
            let name = if l.name.is_empty() {
                "(ungrouped)".to_string()
            } else {
                l.name.clone()
            };
            let note = if !l.exists {
                "not there".to_string()
            } else if l.archived > 0 {
                format!("{} · {} archived", l.sessions, l.archived)
            } else {
                l.sessions.to_string()
            };
            let style = if l.name.is_empty() {
                theme::muted()
            } else {
                theme::heading()
            };
            (name, note, style)
        }
    };
    let room = w.saturating_sub(s.width);
    let note_w = if note.is_empty() { 0 } else { width(&note) + 2 };
    // the name survives longest
    let name_room = room.saturating_sub(note_w).max(room.min(8));
    s.push(truncate(&name, name_room).into_owned(), style);
    if !note.is_empty() && s.width + note_w <= w {
        s.push("  ", theme::text());
        let st = if note == "not there" {
            theme::warn()
        } else {
            theme::faint()
        };
        s.push(note, st);
    }
    s.line()
}

/// The group picker of another machine: which of its groups are shown.
fn render_picker(f: &mut Frame<'_>, area: Rect, p: &GroupPicker) {
    let w = 60u16.min(area.width);
    let inner_w = popup_inner_width(w);
    let error = error_lines(p.error.as_ref(), inner_w);
    // The introduction of the picker that opened by itself, wrapped to the
    // dialog's width, and a blank line (the dialog grows by its lines, or
    // a narrow one would hide groups it has the room for).
    let mut intro = Vec::new();
    if p.auto {
        intro.extend(wrap(
            &[Line::styled(
                "Choose which groups of that machine to show here:",
                theme::secondary(),
            )],
            usize::from(inner_w).max(1),
        ));
        intro.push(Line::from(""));
    }
    let head = intro.len();
    let n = p.lines.len() + 1;
    // head, the lines, the status (or error), the keys
    let want = head + n + error.len().max(1) + 1;
    let rows = u16::try_from(want).unwrap_or(u16::MAX);
    let title = format!("Groups shown of {}", p.host);
    let t = truncate(&title, usize::from(w.saturating_sub(6))).into_owned();
    let inner = popup_for(f, area, (w, rows), &t, Popup::Plain);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let iw = usize::from(inner.width);
    let mut lines = intro;
    // the list scrolls to keep the selected line in view
    let fixed = lines.len() + error.len().max(1) + 1;
    let room = usize::from(inner.height).saturating_sub(fixed).max(1);
    let first = p
        .selected
        .saturating_sub(room - 1)
        .min(n.saturating_sub(room));
    for i in first..n.min(first + room) {
        lines.push(picker_line(p, i, iw));
    }
    if !error.is_empty() {
        lines.extend(error);
    } else if p.busy.is_some() {
        lines.push(Line::styled("saving…", theme::busy()));
    } else {
        lines.push(Line::from(""));
    }
    lines.push(Line::styled(
        "Space tick · Enter save · Esc cancel",
        theme::secondary(),
    ));
    f.render_widget(Paragraph::new(lines), inner);
}

/// A question with `[Y]es`/`[n]o` (the capital one is what Enter means;
/// every question defaults to yes): the message wraps inside the borders,
/// the buttons keep a fixed bottom row (below a blank one) however long
/// the message is; a message too long for the screen is cut instead.
fn render_confirm(f: &mut Frame<'_>, area: Rect, c: &Confirm) {
    let w = 62u16.min(area.width);
    let msg = wrap(
        &[Line::from(c.message.as_str())],
        usize::from(popup_inner_width(w)),
    );
    // the message, a blank row, the buttons
    let rows = u16::try_from(msg.len() + 2).unwrap_or(u16::MAX);
    let kind = if matches!(
        c.kind,
        crate::tui::app::ConfirmKind::Delete(_) | crate::tui::app::ConfirmKind::DeleteGroup(..)
    ) {
        Popup::Danger
    } else {
        Popup::Confirm
    };
    let inner = popup_for(f, area, (w, rows), &c.title, kind);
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

/// Cells of a dialog field's head: the focus marker and the label.
const FIELD_HEAD_W: usize = 11;

/// A field row's head, [`FIELD_HEAD_W`] wide: an accent bar marking the
/// focused field, then the label (accent when focused, calm otherwise).
fn field_head(label: &str, focused: bool) -> Spans<'static> {
    let style = theme::field_label(focused);
    let mut s = Spans::default();
    s.push(if focused { "▌ " } else { "  " }, style);
    s.push(fit(label, FIELD_HEAD_W - 3), style);
    s.push(" ", theme::text());
    s
}

/// An editable field `w` cells wide, filled across its width (one cell of
/// padding before the text); an empty one shows `placeholder`, dimmer and
/// slanted. Returns the spans and the cursor's cell in them.
fn input_spans(
    input: &TextInput,
    w: usize,
    focused: bool,
    placeholder: &str,
) -> (Spans<'static>, usize) {
    let fill = theme::input(focused);
    let lead = usize::from(w >= 4);
    let mut s = Spans::default();
    s.pad_styled(lead, fill);
    let room = w - lead;
    let cursor = if input.value().is_empty() && !placeholder.is_empty() {
        s.push(
            truncate(placeholder, room).into_owned(),
            fill.patch(theme::placeholder()),
        );
        0
    } else {
        let (shown, cursor) = input.view(room);
        s.push(shown, fill);
        cursor
    };
    s.pad_styled(w.saturating_sub(s.width), fill);
    (s.clip(w), lead + cursor)
}

/// A choice field `w` cells wide, filled like an input: the focused one
/// shows that it is a choice (`‹ claude ›`, arrows in the accent).
fn choice_spans(value: &str, w: usize, focused: bool) -> Spans<'static> {
    let fill = theme::input(focused);
    let arrow = fill.patch(theme::key());
    let mut s = Spans::default();
    s.pad_styled(usize::from(w >= 4), fill);
    if focused {
        s.push("‹ ", arrow);
        s.push(
            truncate(value, w.saturating_sub(s.width + 2)).into_owned(),
            fill.add_modifier(Modifier::BOLD),
        );
        s.push(" ›", arrow);
    } else {
        s.push("  ", fill);
        s.push(
            truncate(value, w.saturating_sub(s.width)).into_owned(),
            fill,
        );
    }
    s.pad_styled(w.saturating_sub(s.width), fill);
    s.clip(w)
}

/// Width of the form dialogs (new session, fork) in `area`.
fn form_width(area: Rect) -> u16 {
    78u16.min(area.width)
}

/// A field of a form dialog.
enum FormField<'a> {
    /// Label, the text field, what it shows while empty.
    Input(&'static str, &'a TextInput, &'static str),
    /// Label, the chosen value.
    Choice(&'static str, String),
}

/// A form dialog (new session, fork).
struct Form<'a> {
    title: String,
    fields: Vec<FormField<'a>>,
    /// The focused field; none while a request is in flight.
    focus: Option<usize>,
    error: Option<&'a String>,
    /// Shown while a request is in flight.
    busy: Option<&'static str>,
    /// The keys line.
    keys: &'static str,
}

/// A form dialog: its fields (a row apart where there is room, so each
/// reads as a field of its own), a blank row, the status (or the error),
/// the keys.
fn render_form(f: &mut Frame<'_>, area: Rect, form: &Form<'_>) {
    let w = form_width(area);
    let error = error_lines(form.error, popup_inner_width(w));
    let extra = u16::try_from(error.len().saturating_sub(1)).unwrap_or(u16::MAX);
    let fields = u16::try_from(form.fields.len()).unwrap_or(u16::MAX);
    let rows = (fields + 3).saturating_add(extra);
    let spaced = area.height >= rows + fields - 1 + 4;
    let rows = if spaced { rows + fields - 1 } else { rows };
    let inner = popup_for(f, area, (w, rows), &form.title, Popup::Create);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let field_w = usize::from(inner.width).saturating_sub(FIELD_HEAD_W).max(1);
    let mut lines: Vec<Line<'_>> = Vec::new();
    let mut cursor: Option<(u16, u16)> = None;
    for (i, field) in form.fields.iter().enumerate() {
        if spaced && i > 0 {
            lines.push(Line::from(""));
        }
        let row = lines.len();
        let focused = form.focus == Some(i);
        match field {
            FormField::Input(label, input, placeholder) => {
                let mut spans = field_head(label, focused);
                let (s, c) = input_spans(input, field_w, focused, placeholder);
                spans.extend(s);
                if focused {
                    let x = inner
                        .x
                        .saturating_add(u16::try_from(FIELD_HEAD_W + c).unwrap_or(u16::MAX));
                    let y = inner
                        .y
                        .saturating_add(u16::try_from(row).unwrap_or(u16::MAX));
                    cursor = Some((x, y));
                }
                lines.push(spans.line());
            }
            FormField::Choice(label, value) => {
                let mut spans = field_head(label, focused);
                spans.extend(choice_spans(value, field_w, focused));
                lines.push(spans.line());
            }
        }
    }
    lines.push(Line::from(""));
    if !error.is_empty() {
        lines.extend(error);
    } else if let Some(busy) = form.busy {
        lines.push(Line::styled(busy, theme::busy()));
    } else {
        lines.push(Line::from(""));
    }
    lines.push(Line::styled(form.keys, theme::secondary()));
    f.render_widget(Paragraph::new(lines), inner);
    if let Some((x, y)) = cursor {
        if x < inner.x + inner.width && y < inner.y + inner.height {
            f.set_cursor_position(Position::new(x, y));
        }
    }
}

fn yes_no(b: bool) -> String {
    if b { "yes" } else { "no" }.to_string()
}

fn render_new(app: &App, f: &mut Frame<'_>, area: Rect, form: &NewForm) {
    let w = form_width(area);
    // (another machine's: said in the title, this machine's as before;
    // the parent's title gives way to the machine)
    let on = crate::tui::app::on_machine(&form.host);
    let title = match &form.parent {
        Some((_, p)) => format!(
            "New child of '{}'{on}",
            truncate(
                p,
                usize::from(w.saturating_sub(26)).saturating_sub(cells(&on))
            )
        ),
        None => format!("New session{on}"),
    };
    // (the tools and accounts of the machine chosen)
    let machine = app.choices_for(&form.host);
    let order = form.fields();
    let fields = order
        .iter()
        .map(|field| match field {
            NewField::Machine => FormField::Choice(
                "Machine",
                match (&form.host, form.machine) {
                    (HostId::Local, _) => format!("{} (this machine)", app.settings.machine_name),
                    (h, MachineField::Fixed) => format!("{h} (the parent's)"),
                    (h, _) => h.to_string(),
                },
            ),
            NewField::Title => FormField::Input(
                "Name",
                &form.title,
                "optional: defaults to the directory name",
            ),
            NewField::Path => FormField::Input("Path", &form.path, ""),
            NewField::Group => FormField::Input("Group", &form.group, "none"),
            NewField::Tool => FormField::Choice(
                "Tool",
                machine.tools.get(form.tool).cloned().unwrap_or_default(),
            ),
            NewField::Account => FormField::Choice(
                "Account",
                match form.account.checked_sub(1) {
                    None => match &machine.default_account {
                        Some(a) => format!("default ({a})"),
                        None => "default".into(),
                    },
                    Some(i) => machine.accounts.get(i).cloned().unwrap_or_default(),
                },
            ),
            NewField::Start => FormField::Choice("Start", yes_no(form.start)),
        })
        .collect();
    render_form(
        f,
        area,
        &Form {
            title,
            fields,
            focus: form
                .busy
                .is_none()
                .then(|| order.iter().position(|x| *x == form.focus))
                .flatten(),
            error: form.error.as_ref(),
            busy: form.busy.map(|_| "creating…"),
            keys: "Tab/↑↓ field · ←→ change · Enter create · Esc cancel",
        },
    );
}

/// The fork dialog: like the new-session dialog, with the name and group
/// prefilled (the fork has its source's path, tool and account).
fn render_fork(f: &mut Frame<'_>, area: Rect, form: &ForkForm) {
    let w = form_width(area);
    // (another machine's: said in the title, this machine's as before)
    let on = crate::tui::app::on_machine(&form.host);
    let title = format!(
        "Fork '{}'{on}",
        truncate(
            &form.source.1,
            usize::from(w.saturating_sub(14)).saturating_sub(on.chars().count())
        )
    );
    let fields = ForkField::ALL
        .iter()
        .map(|field| match field {
            ForkField::Title => FormField::Input("Name", &form.title, "default: <title>-fork"),
            ForkField::Group => FormField::Input("Group", &form.group, "none"),
            ForkField::Start => FormField::Choice("Start", yes_no(form.start)),
        })
        .collect();
    render_form(
        f,
        area,
        &Form {
            title,
            fields,
            focus: form
                .busy
                .is_none()
                .then(|| ForkField::ALL.iter().position(|x| *x == form.focus))
                .flatten(),
            error: form.error.as_ref(),
            busy: form.busy.map(|_| "forking…"),
            keys: "Tab/↑↓ field · ←→ change · Enter fork · Esc cancel",
        },
    );
}

/// A dialog's error message, wrapped to the dialog's content width `w`
/// (the dialog grows by the extra lines: an error such as "a session
/// titled '…' already exists in group '…'" must be readable in full).
fn error_lines(error: Option<&String>, w: u16) -> Vec<Line<'static>> {
    error.map_or_else(Vec::new, |e| {
        wrap(
            &[Line::styled(e.clone(), theme::error_text())],
            usize::from(w).max(1),
        )
    })
}

/// The title of a prompt about `session` of machine `host` ("Rename
/// '<session>'"), at most `max` cells wide. This machine's is cut at its
/// end, as it always was (cell for cell as before other machines). Another
/// machine's says where ("… on nugget"): the session's title is shortened
/// first, then the dialog's own words, so the quote marks and the machine
/// show for as long as they fit (the machine is the one hint that the
/// session is elsewhere).
fn prompt_title(title: &str, session: &str, host: &HostId, max: usize) -> String {
    if host.is_local() {
        return truncate(&format!("{title} '{session}'"), max).into_owned();
    }
    let on = crate::tui::app::on_machine(host);
    // (the quote marks, and a space after the dialog's words)
    let words = if title.is_empty() {
        0
    } else {
        cells(title) + 1
    };
    let room = max.saturating_sub(words + 2 + cells(&on));
    let tail = format!("'{}'{on}", truncate(session, room.max(1)));
    let head = truncate(title, max.saturating_sub(cells(&tail) + 1));
    // (no room for the dialog's words: no space before the quote either)
    let t = if head.is_empty() {
        tail
    } else {
        format!("{head} {tail}")
    };
    truncate(&t, max).into_owned()
}

fn render_prompt(f: &mut Frame<'_>, area: Rect, p: &Prompt, title: &str, label: &str, hint: &str) {
    let w = 66u16.min(area.width);
    let error = error_lines(p.error.as_ref(), popup_inner_width(w));
    let extra = u16::try_from(error.len().saturating_sub(1)).unwrap_or(u16::MAX);
    // the field, the status (or the error), the keys
    let rows = 3u16.saturating_add(extra);
    let t = prompt_title(
        title,
        &p.session_title,
        &p.host,
        usize::from(w.saturating_sub(6)),
    );
    let inner = popup_for(f, area, (w, rows), &t, Popup::Plain);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let focused = p.busy.is_none();
    let mut first = Spans::default();
    first.push(
        if focused { "▌ " } else { "  " },
        theme::field_label(focused),
    );
    first.push(format!("{label} "), theme::field_label(focused));
    let head_w = first.width;
    let field_w = usize::from(inner.width).saturating_sub(head_w).max(1);
    let (spans, c) = input_spans(&p.input, field_w, focused, "");
    first.extend(spans);
    let mut lines = vec![first.line()];
    if !error.is_empty() {
        lines.extend(error);
    } else if p.busy.is_some() {
        lines.push(Line::styled("saving…", theme::busy()));
    } else {
        lines.push(Line::from(""));
    }
    lines.push(Line::styled(hint.to_string(), theme::secondary()));
    f.render_widget(Paragraph::new(lines), inner);
    if focused {
        let x = inner
            .x
            .saturating_add(u16::try_from(head_w + c).unwrap_or(u16::MAX));
        if x < inner.x + inner.width {
            f.set_cursor_position(Position::new(x, inner.y));
        }
    }
}

#[cfg(test)]
mod tests;
