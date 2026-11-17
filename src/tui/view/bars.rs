//! The bars around the panes: the header (app name, counts per status,
//! health), the status filter chips, the section titles with the divider,
//! and the footer (key hints, messages, the filter input).

use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::Modifier;
use ratatui::text::Line;
use ratatui::widgets::Paragraph;

use super::{Spans, list_scroll, push_warning};
use crate::core::model::Status;
use crate::tui::app::{App, Level, Mode, STATUS_CYCLE};
use crate::tui::input::TextInput;
use crate::tui::keys::Cmd;
use crate::tui::layout::Areas;
use crate::tui::rows::{Counts, Row, count_statuses, status_index};
use crate::tui::text::{truncate, width};
use crate::tui::theme::{self, glyph, status_style};

const VERSION: &str = concat!("v", env!("CARGO_PKG_VERSION"));

/// Statuses in display order: the order Tab cycles the filter through.
fn statuses() -> impl Iterator<Item = Status> {
    STATUS_CYCLE.iter().filter_map(|s| *s)
}

// ----- header ----------------------------------------------------------------

pub(super) fn render_header(app: &App, f: &mut Frame<'_>, a: &Areas) {
    let Some(r) = a.header else {
        return;
    };
    // Without a footer the filter input takes the header line.
    if a.footer.is_none() {
        if let Mode::Filter(input) = &app.mode {
            render_filter_input(app, f, r, input);
            return;
        }
    }
    // The listed sessions: archived ones count while they are shown, so
    // the chips (filters over the list) match its rows.
    let counts = count_statuses(&app.sessions);
    let w = usize::from(r.width);
    f.render_widget(
        Paragraph::new(header_line(app, &counts, w, a.chips.is_none())),
        r,
    );
    if let Some(c) = a.chips {
        f.render_widget(
            Paragraph::new(chips_line(app, &counts, usize::from(c.width))),
            c,
        );
    }
}

/// "agent-swarm · group", plus the active filters when there is no chips
/// line to show them.
fn brand(app: &App, with_filters: bool) -> Spans<'static> {
    let mut s = Spans::default();
    s.push(" ", theme::text());
    s.push("agent-swarm", theme::heading());
    if let Some(g) = &app.settings.scope_group {
        s.push(" · ", theme::muted());
        s.push(truncate(g, 24).into_owned(), theme::scope());
    }
    if with_filters {
        if let Some(st) = app.status_filter {
            s.push("  ", theme::text());
            s.push(
                format!(" {} {st} ", glyph(st)),
                theme::active_chip(Some(st)),
            );
        }
        if !app.filter.trim().is_empty() && !matches!(app.mode, Mode::Filter(_)) {
            s.push("  ", theme::text());
            s.push(
                format!("/{}", truncate(app.filter.trim(), 20)),
                theme::key(),
            );
        }
    }
    s
}

/// Counts per status: "◐ 2 waiting · ● 3 running" or compact "◐2 ●3".
fn count_spans(app: &App, counts: &Counts, full: bool) -> Spans<'static> {
    let mut s = Spans::default();
    if !app.loaded {
        s.push("loading…", theme::secondary());
        return s;
    }
    for st in statuses() {
        let n = counts[status_index(st)];
        if n == 0 {
            continue;
        }
        if s.width > 0 {
            s.push(if full { " · " } else { " " }, theme::muted());
        }
        if full {
            s.push(glyph(st), status_style(st));
            s.push(format!(" {n} {st}"), theme::status_label(st));
        } else {
            s.push(format!("{}{n}", glyph(st)), theme::status_count(st));
        }
    }
    if s.width == 0 {
        s.push("no sessions", theme::secondary());
    }
    s
}

/// Health of the data sources (and of `[keys]`): the most important
/// indicator, kept when everything else is dropped.
fn health(app: &App) -> Spans<'static> {
    let mut s = Spans::default();
    if let Some(e) = &app.fatal {
        s.push(e.clone(), theme::error());
    } else if let Some(e) = &app.pass_error {
        s.push(format!("db ✗ {e}"), theme::error());
    } else if let Some(e) = &app.tmux_error {
        s.push(format!("tmux ✗ {e}"), theme::error());
    } else if let Some(snap) = &app.snapshot {
        if snap.server_running {
            s.push("tmux ", theme::text());
            s.push("✓", theme::ok());
        } else {
            s.push("tmux: no server", theme::text());
        }
    }
    if !app.keymap.problems().is_empty() {
        // Until the config is fixed; the keybinding screen says what is wrong.
        if s.width > 0 {
            s.push(" · ", theme::muted());
        }
        s.push("⚠ ", theme::warn());
        s.push("[keys]", theme::text().add_modifier(Modifier::BOLD));
    }
    s
}

fn right_side(health: &Spans<'static>, pass: Option<&str>, version: bool) -> Spans<'static> {
    let mut s = Spans::default();
    let sep = |s: &mut Spans<'static>| {
        if s.width > 0 {
            s.push(" · ", theme::muted());
        }
    };
    if let Some(p) = pass {
        s.push(p.to_string(), theme::secondary());
    }
    if health.width > 0 {
        sep(&mut s);
        for sp in &health.spans {
            s.push(sp.content.clone(), sp.style);
        }
    }
    if version {
        sep(&mut s);
        s.push(VERSION, theme::secondary());
    }
    s
}

fn header_line(app: &App, counts: &Counts, w: usize, one_line: bool) -> Line<'static> {
    let left = brand(app, one_line);
    let health = health(app);
    let pass = app.pass_ms.map(|ms| format!("pass {ms:.1}ms"));
    // Drop the least useful parts first: pass time, version, then the
    // status words; health always stays.
    for full in [true, false] {
        let counts = count_spans(app, counts, full);
        let variants: &[(bool, bool)] = if full {
            &[(true, true), (false, true), (false, false)]
        } else {
            &[(false, true), (false, false)]
        };
        for &(with_pass, with_version) in variants {
            let right = right_side(&health, pass.as_deref().filter(|_| with_pass), with_version);
            let need = left.width + 2 + counts.width + 2 + right.width + 1;
            if need <= w {
                return assemble(left, Some(counts), right, w);
            }
        }
    }
    // Too narrow for everything: health first, then what fits of the rest.
    let right = right_side(&health, None, false);
    let right = right.clip(
        (w / 2)
            .max(w.saturating_sub(left.width + 2))
            .saturating_sub(1),
    );
    let mut l = left;
    l.push("  ", theme::text());
    l.extend(count_spans(app, counts, false));
    let l = l.clip(w.saturating_sub(right.width + 2));
    assemble(l, None, right, w)
}

fn assemble(
    mut left: Spans<'static>,
    counts: Option<Spans<'static>>,
    right: Spans<'static>,
    w: usize,
) -> Line<'static> {
    if let Some(c) = counts {
        left.push("  ", theme::text());
        left.extend(c);
    }
    let pad = w.saturating_sub(left.width + right.width + 1);
    left.pad(pad);
    left.extend(right);
    left.clip(w).line()
}

/// The status filter as chips ("All 9  ◐ 1  ● 2 …"): the active one in
/// reverse video with its name; Tab moves to the next one on the right.
fn chips_line(app: &App, counts: &Counts, w: usize) -> Line<'static> {
    let total: usize = counts.iter().sum();
    let mut s = Spans::default();
    s.push(" ", theme::text());
    for st in STATUS_CYCLE {
        let active = app.status_filter == st;
        let n = match st {
            None => total,
            Some(st) => counts[status_index(st)],
        };
        // "starting" is transient: a chip only while it matters.
        if st == Some(Status::Starting) && n == 0 && !active {
            continue;
        }
        if s.width > 1 {
            s.push(" ", theme::text());
        }
        match st {
            None if active => s.push(format!(" All {n} "), theme::active_chip(None)),
            None => s.push(format!(" All {n} "), theme::filter_chip(theme::text())),
            Some(st) if active => s.push(
                format!(" {} {st} {n} ", glyph(st)),
                theme::active_chip(Some(st)),
            ),
            Some(st) => {
                let (lead, gs, ns) = if n == 0 {
                    (theme::text(), theme::faint(), theme::faint())
                } else {
                    let chip = theme::filter_chip;
                    (
                        chip(theme::text()),
                        chip(status_style(st)),
                        chip(theme::text()),
                    )
                };
                s.push(" ", lead);
                s.push(glyph(st), gs);
                s.push(format!(" {n} "), ns);
            }
        }
    }
    // The recover banner, right-aligned: it outranks the extras below,
    // which only show where they fit next to it.
    let banner = banner_for(app, w.saturating_sub(s.width + 3));
    let reserved = banner.as_deref().map_or(0, |b| width(b) + 3);
    let extra = |s: &mut Spans<'static>, part: Spans<'static>| {
        if s.width + 3 + part.width + reserved <= w {
            s.push("   ", theme::text());
            s.extend(part);
        }
    };
    if !app.filter.trim().is_empty() && !matches!(app.mode, Mode::Filter(_)) {
        let mut p = Spans::default();
        p.push(format!("/{}", app.filter.trim()), theme::key());
        extra(&mut s, p);
    }
    if let Some(k) = app
        .keymap
        .label(Cmd::ClearFilters)
        .filter(|_| app.filtering())
    {
        let mut p = Spans::default();
        p.push(k, theme::key());
        p.push(" clears", theme::secondary());
        extra(&mut s, p);
    }
    if app.show_archived {
        let mut p = Spans::default();
        p.push("+archived", theme::text().add_modifier(Modifier::ITALIC));
        extra(&mut s, p);
    }
    if let Some(text) = banner {
        s.pad(w.saturating_sub(s.width + width(&text) + 1));
        push_warning(&mut s, &text);
    }
    s.clip(w).line()
}

/// The recover banner in at most `room` cells: the sentence, or a short
/// form when that does not fit.
fn banner_for(app: &App, room: usize) -> Option<String> {
    let long = recover_banner(app)?;
    let text = if width(&long) <= room {
        long
    } else {
        match app.keymap.label(Cmd::Recover) {
            Some(k) => format!("⚠ {} to recover ({k})", app.recover.count),
            None => format!("⚠ {} to recover", app.recover.count),
        }
    };
    Some(truncate(&text, room).into_owned())
}

// ----- section titles and divider ---------------------------------------------

pub(super) fn render_titles(app: &App, f: &mut Frame<'_>, a: &Areas) {
    let buf = f.buffer_mut();
    if let Some(d) = a.divider {
        let top = a.titles.map_or(d.y, |t| t.y + t.height);
        for y in top..d.y + d.height {
            buf[(d.x, y)].set_symbol("│").set_style(theme::muted());
        }
    }
    let Some(t) = a.titles else {
        return;
    };
    // Left: "SESSIONS 9" (or "3/9" while filtering), scroll position, rule.
    // Archived sessions count while they are listed.
    let lw = usize::from(a.list.width);
    let total = app.sessions.len();
    let mut l = Spans::default();
    l.push(" ", theme::text());
    l.push("SESSIONS", theme::heading());
    if app.loaded {
        let n = if app.filtering() {
            let shown = app
                .rows
                .iter()
                .filter(|r| matches!(r, Row::Session { .. }))
                .count();
            format!(" {shown}/{total}")
        } else {
            format!(" {total}")
        };
        l.push(n, theme::text());
    }
    l.push(" ", theme::text());
    let h = usize::from(a.list_inner.height);
    let mut more = Spans::default();
    if h > 0 && app.rows.len() > h {
        let scroll = list_scroll(app, h);
        let below = app.rows.len().saturating_sub(scroll + h);
        if scroll > 0 {
            more.push(format!(" ↑{scroll}"), theme::text());
        }
        if below > 0 {
            more.push(format!(" ↓{below}"), theme::text());
        }
        more.push(" ", theme::text());
    }
    // The rule runs into the divider's junction; alone it stops short of
    // the edge.
    let end_gap = usize::from(a.preview.is_none());
    let rule = lw.saturating_sub(l.width + more.width + end_gap);
    l.push("─".repeat(rule), theme::muted());
    l.extend(more);
    let mut line = l.clip(lw);
    line.pad(lw.saturating_sub(line.width));
    if let (Some(_), Some(p)) = (a.divider, a.preview) {
        line.push("┬", theme::muted());
        let pw = usize::from(p.outer.width);
        let mut r = Spans::default();
        r.push("─ ", theme::muted());
        r.push("PREVIEW", theme::heading());
        r.push(" ", theme::text());
        r.push("─".repeat(pw.saturating_sub(r.width)), theme::muted());
        line.extend(r.clip(pw));
    }
    f.render_widget(Paragraph::new(line.line()), t);
}

// ----- footer ----------------------------------------------------------------

/// One key hint: the action (its key comes from the keymap), its word,
/// its group (session actions, navigation, app) and importance (1 = kept
/// longest).
struct Hint {
    cmd: Cmd,
    label: &'static str,
    group: u8,
    prio: u8,
}

const fn hint(cmd: Cmd, label: &'static str, group: u8, prio: u8) -> Hint {
    Hint {
        cmd,
        label,
        group,
        prio,
    }
}

/// In display order; the app group is drawn right-aligned.
const HINTS: [Hint; 16] = [
    hint(Cmd::Attach, "attach", 0, 3),
    hint(Cmd::New, "new", 0, 4),
    hint(Cmd::NewChild, "child", 0, 14),
    hint(Cmd::Start, "start", 0, 6),
    hint(Cmd::Stop, "stop", 0, 7),
    hint(Cmd::Restart, "restart", 0, 11),
    hint(Cmd::Delete, "delete", 0, 10),
    hint(Cmd::Rename, "rename", 0, 12),
    hint(Cmd::Move, "move", 0, 13),
    hint(Cmd::Ack, "ack", 0, 15),
    hint(Cmd::Filter, "filter", 1, 5),
    hint(Cmd::NextStatus, "status", 1, 8),
    hint(Cmd::NextWaiting, "waiting", 1, 9),
    hint(Cmd::ToggleArchived, "archived", 1, 16),
    hint(Cmd::Keys, "keys", 2, 1),
    hint(Cmd::Quit, "quit", 2, 2),
];

const APP_GROUP: u8 = 2;

/// Hints at least this important stay even when they do not fit.
const ALWAYS: u8 = 2;

/// Gap between two hints of one group, and the group separator.
const GAP: &str = "  ";
const GROUP_SEP: &str = "  │  ";

/// Cells of [`GROUP_SEP`].
const GROUP_SEP_W: usize = 5;

/// A hint as drawn: the key chip and the word.
struct Shown<'a> {
    hint: &'a Hint,
    key: String,
}

fn hint_width(h: &Shown<'_>) -> usize {
    width(&h.key) + 2 + 1 + width(h.hint.label)
}

fn push_hint(s: &mut Spans<'static>, key: &str, label: &str) {
    s.push(format!(" {key} "), theme::key_chip());
    s.push(format!(" {label}"), theme::text());
}

/// Width of the hints in `set` (bit i = `hints[i]`): the left groups with
/// their gaps and separators, and the right-aligned app group.
fn hints_width(set: u32, hints: &[Shown<'_>], widths: &[usize]) -> (usize, usize) {
    let (mut left, mut right) = (0, 0);
    let mut last_group: Option<u8> = None;
    for (i, h) in hints.iter().enumerate() {
        if set & (1 << i) == 0 {
            continue;
        }
        let w = widths[i];
        if h.hint.group == APP_GROUP {
            right += w + if right > 0 { GAP.len() } else { 0 };
            continue;
        }
        left += w + match last_group {
            None => 0,
            Some(g) if g == h.hint.group => GAP.len(),
            Some(_) => GROUP_SEP_W,
        };
        last_group = Some(h.hint.group);
    }
    (left, right)
}

/// The hints that fit in `w` cells: added by importance until the next
/// one does not fit (so the least important ones go first).
fn fitting_hints(hints: &[Shown<'_>], w: usize) -> u32 {
    let widths: Vec<usize> = hints.iter().map(hint_width).collect();
    let mut order: Vec<usize> = (0..hints.len()).collect();
    order.sort_by_key(|&i| hints[i].hint.prio);
    let mut set = 0u32;
    for &i in &order {
        let next = set | (1 << i);
        let (l, r) = hints_width(next, hints, &widths);
        let need = 1 + l + if l > 0 && r > 0 { GROUP_SEP_W } else { 0 } + r + 1;
        // The keys and quit hints stay even when they do not fit.
        if need > w && hints[i].hint.prio > ALWAYS {
            break;
        }
        set = next;
    }
    set
}

/// The hints of the bound actions (an unbound action has no hint, and
/// leaves no gap).
fn bound_hints(app: &App) -> Vec<Shown<'static>> {
    HINTS
        .iter()
        .filter_map(|h| app.keymap.label(h.cmd).map(|key| Shown { hint: h, key }))
        .collect()
}

fn hints_line(app: &App, w: usize) -> Line<'static> {
    let hints = bound_hints(app);
    let set = fitting_hints(&hints, w);
    let enter = match app.selected_row() {
        Some(Row::Group { .. }) => "fold",
        _ => "attach",
    };
    let mut left = Spans::default();
    let mut right = Spans::default();
    left.push(" ", theme::text());
    let mut last_group: Option<u8> = None;
    for (i, h) in hints.iter().enumerate() {
        if set & (1 << i) == 0 {
            continue;
        }
        let label = if h.hint.cmd == Cmd::Attach {
            enter
        } else {
            h.hint.label
        };
        if h.hint.group == APP_GROUP {
            if right.width > 0 {
                right.push(GAP, theme::text());
            }
            push_hint(&mut right, &h.key, label);
            continue;
        }
        match last_group {
            None => {}
            Some(g) if g == h.hint.group => left.push(GAP, theme::text()),
            Some(_) => left.push(GROUP_SEP, theme::muted()),
        }
        last_group = Some(h.hint.group);
        push_hint(&mut left, &h.key, label);
    }
    // The app group sits at the right edge; close to the rest it gets a
    // group separator.
    let pad = w.saturating_sub(left.width + right.width + 1);
    if left.width > 1 && right.width > 0 && pad < 2 * GROUP_SEP_W {
        left.pad(pad.saturating_sub(GROUP_SEP_W));
        left.push(GROUP_SEP, theme::muted());
    } else {
        left.pad(pad);
    }
    left.extend(right);
    left.clip(w).line()
}

/// A message on the left, the keys and quit hints on the right when there
/// is room.
fn message_line(app: &App, msg: Spans<'static>, w: usize) -> Line<'static> {
    let mut right = Spans::default();
    for h in HINTS.iter().filter(|h| h.group == APP_GROUP) {
        if let Some(k) = app.keymap.label(h.cmd) {
            if right.width > 0 {
                right.push(GAP, theme::text());
            }
            push_hint(&mut right, &k, h.label);
        }
    }
    let mut s = Spans::default();
    s.push(" ", theme::text());
    if 1 + msg.width + 2 + right.width < w {
        s.extend(msg);
        s.pad(w.saturating_sub(s.width + right.width + 1));
        s.extend(right);
    } else {
        s.extend(msg.clip(w.saturating_sub(2)));
    }
    s.clip(w).line()
}

/// The footer: the filter input while typing one, else a transient
/// message, else the recover banner (when the header has no chips line
/// for it), else the key hints.
pub(super) fn render_footer(app: &App, f: &mut Frame<'_>, a: &Areas) {
    let Some(r) = a.footer else {
        return;
    };
    if let Mode::Filter(input) = &app.mode {
        render_filter_input(app, f, r, input);
        return;
    }
    let w = usize::from(r.width);
    // Room for the banner next to the help and quit chips.
    let banner = if a.chips.is_none() {
        banner_for(app, w.saturating_sub(22))
    } else {
        None
    };
    let line = if let Some(fl) = &app.flash {
        let style = match fl.level {
            Level::Info => theme::text(),
            Level::Ok => theme::ok(),
            Level::Error => theme::error(),
        };
        let mut msg = Spans::default();
        msg.push(fl.text.replace('\n', " "), style);
        message_line(app, msg, w)
    } else if let Some(text) = banner {
        let mut msg = Spans::default();
        push_warning(&mut msg, &text);
        message_line(app, msg, w)
    } else {
        hints_line(app, w)
    };
    f.render_widget(Paragraph::new(line), r);
}

/// The hint of the filter input: " ⏎ keep · Esc clear " (from the keymap).
fn filter_hint(app: &App) -> String {
    let parts: Vec<String> = [(Cmd::FilterKeep, "keep"), (Cmd::FilterClear, "clear")]
        .into_iter()
        .filter_map(|(c, what)| app.keymap.label(c).map(|k| format!("{k} {what}")))
        .collect();
    if parts.is_empty() {
        String::new()
    } else {
        format!(" {} ", parts.join(" · "))
    }
}

fn render_filter_input(app: &App, f: &mut Frame<'_>, area: Rect, input: &TextInput) {
    let w = usize::from(area.width);
    let hint = filter_hint(app);
    let hint = hint.as_str();
    let show_hint = w >= 40 && !hint.is_empty();
    let input_w = w
        .saturating_sub(2)
        .saturating_sub(if show_hint { width(hint) } else { 0 });
    let (shown, cursor) = input.view(input_w);
    let mut s = Spans::default();
    s.push(" ", theme::text());
    s.push("/", theme::key());
    s.push(shown, theme::text().add_modifier(Modifier::BOLD));
    if show_hint {
        s.pad(w.saturating_sub(s.width + width(hint)));
        s.push(hint, theme::secondary());
    }
    f.render_widget(Paragraph::new(s.clip(w).line()), area);
    let x = area.x + 2 + u16::try_from(cursor).unwrap_or(0);
    if x < area.x + area.width {
        f.set_cursor_position(Position::new(x, area.y));
    }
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
    let press = app
        .keymap
        .label(Cmd::Recover)
        .map(|k| format!(" — press {k} to recover"))
        .unwrap_or_default();
    Some(if app.recover.after_server_exit {
        format!("⚠ {n} {s} {were} running before the last server exit{press}")
    } else {
        format!("⚠ {n} {s} {were} meant to be running but died{press}")
    })
}
