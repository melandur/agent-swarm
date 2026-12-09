//! The bars around the panes: the header (logo and app name, counts per
//! status, health), the status filter chips, the section titles with the divider,
//! and the footer below its rule (key hints, messages, the filter input).
//!
//! The footer is the one place for key hints, in three groups: what the
//! selected row offers (labelled for it, only what it takes), the list's
//! actions, and the app's at the right edge.

use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::Modifier;
use ratatui::text::Line;
use ratatui::widgets::Paragraph;

use super::{Spans, list_scroll, push_warning};
use crate::core::model::Status;
use crate::tui::app::{App, EnterAction, Level, Mode, STATUS_CYCLE};
use crate::tui::input::TextInput;
use crate::tui::keys::Cmd;
use crate::tui::layout::Areas;
use crate::tui::rows::{Counts, Row, count_statuses, status_index};
use crate::tui::text::{truncate, width};
use crate::tui::theme::{self, glyph};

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
    // The listed sessions (of this machine and the connected ones; rows
    // shown from what was known before are not counted): archived ones
    // count while they are shown, so the chips (filters over the list)
    // match its rows.
    let counts = count_statuses(app.counted_sessions());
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
/// line to show them; with `logo` agent-deck's logo before the name,
/// "● ● ○ agent-swarm": its dots a cell apart and always green, orange and
/// grey, a fixed brand mark.
fn brand(app: &App, with_filters: bool, logo: bool) -> Spans<'static> {
    let mut s = Spans::default();
    s.push(" ", theme::text());
    if logo {
        for (dot, role) in theme::LOGO {
            s.push(dot, theme::logo(role));
            s.push(" ", theme::text());
        }
    }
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

/// Counts per status: "◉ 2 waiting · ● 3 running" or compact "◉ 2 ● 3",
/// each in its status colour as agent-deck draws them (the words in the
/// theme's colour for status words).
fn count_spans(app: &App, counts: &Counts, full: bool) -> Spans<'static> {
    let mut s = Spans::default();
    if !app.local.loaded {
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
        s.push(format!("{} {n}", glyph(st)), theme::status_count(st));
        if full {
            s.push(format!(" {st}"), theme::status_label(st));
        }
    }
    if s.width == 0 {
        s.push("no sessions", theme::secondary());
    }
    s
}

/// Health of this machine's data sources (and of `[keys]`): the most
/// important indicator, kept when everything else is dropped.
fn health(app: &App) -> Spans<'static> {
    let mut s = Spans::default();
    let local = &app.local;
    if let Some(e) = &app.fatal {
        s.push(e.clone(), theme::error());
    } else if let Some(e) = &local.pass_error {
        s.push(format!("db ✗ {e}"), theme::error());
    } else if let Some(e) = &local.tmux_error {
        s.push(format!("tmux ✗ {e}"), theme::error());
    } else if let Some(snap) = &local.snapshot {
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
    let health = health(app);
    let pass = app.local.pass_ms.map(|ms| format!("pass {ms:.1}ms"));
    // Drop the least useful parts first: the logo (shown only with
    // everything else), pass time, version, then the status words; health
    // always stays.
    let left = brand(app, one_line, true);
    let words = count_spans(app, counts, true);
    let right = right_side(&health, pass.as_deref(), true);
    let need = left.width + 2 + words.width + 2 + right.width + 1;
    if need <= w {
        return assemble(left, Some(words), right, w);
    }
    let left = brand(app, one_line, false);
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

/// The status filter as chips ("All 9  ◉ 1  ● 2 …"): the active one in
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
                // glyph and count in the status colour (agent-deck's pills)
                let (lead, gs, ns) = if n == 0 {
                    (theme::text(), theme::faint(), theme::faint())
                } else {
                    let chip = theme::filter_chip;
                    (
                        chip(theme::text()),
                        chip(theme::status_count(st)),
                        chip(theme::status_count(st)),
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
            Some(k) => format!("⚠ {} to recover ({k})", app.recover_total()),
            None => format!("⚠ {} to recover", app.recover_total()),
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
    let total = app.counted_sessions().count();
    let mut l = Spans::default();
    l.push(" ", theme::text());
    l.push("SESSIONS", theme::heading());
    if app.local.loaded {
        let n = if app.filtering() {
            let shown = app
                .rows
                .iter()
                .filter(|r| {
                    matches!(r, Row::Session { host, .. }
                        if app.world(host).is_some_and(|w| w.live()))
                })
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
        // dim, as agent-deck's "+3 above" / "+16 below"
        if scroll > 0 {
            more.push(format!(" ↑{scroll}"), theme::secondary());
        }
        if below > 0 {
            more.push(format!(" ↓{below}"), theme::secondary());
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

/// The footer's groups of key hints, left to right.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Group {
    /// What the selected row offers (labelled for it).
    Selection,
    /// The list: filters, the next waiting session, archived ones.
    List,
    /// The keybinding screen and quit, at the right edge.
    App,
}

/// One key hint as the footer shows it: the key (from the keymap), what
/// it does, its group and importance (1 = kept longest).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Hint {
    pub cmd: Cmd,
    pub key: String,
    pub label: &'static str,
    pub group: Group,
    pub prio: u8,
}

/// Importance of an action's hint: the order in which hints go as the
/// footer gets narrower (the last first). It keeps each group's own order
/// (the selection's most useful actions, then filter and status, ...), and
/// `keys` and `quit` stay as long as anything does.
fn prio(cmd: Cmd) -> u8 {
    const ORDER: [Cmd; 21] = [
        Cmd::Keys,
        Cmd::Quit,
        Cmd::Attach,
        Cmd::Connect,
        Cmd::HostGroups,
        Cmd::New,
        Cmd::Filter,
        Cmd::Start,
        Cmd::Stop,
        Cmd::Ack,
        Cmd::NextStatus,
        Cmd::NextWaiting,
        Cmd::Delete,
        Cmd::Restart,
        Cmd::Rename,
        Cmd::Move,
        Cmd::NewChild,
        Cmd::Fork,
        Cmd::ForkOptions,
        Cmd::ToggleArchived,
        Cmd::CopyName,
    ];
    // (folding a group with another key ranks as Enter does)
    let cmd = match cmd {
        Cmd::ToggleGroup | Cmd::Collapse | Cmd::Expand => Cmd::Attach,
        c => c,
    };
    ORDER
        .iter()
        .position(|c| *c == cmd)
        .and_then(|i| u8::try_from(i + 1).ok())
        .unwrap_or(u8::MAX)
}

/// What the selected row offers, in display order, labelled for it: only
/// actions it takes ([`App::offers`]) and that have a key (an unbound one
/// leaves no gap).
fn selection_hints(app: &App) -> Vec<(Cmd, &'static str)> {
    // Another machine's rows: connect (or disconnect) and its groups too.
    let link = app
        .selected_row()
        .and_then(|r| app.world(r.host()))
        .and_then(|w| w.link.as_ref());
    let connect: &'static str = if link.is_some_and(|l| l.open_or_opening()) {
        "disconnect"
    } else {
        "connect"
    };
    let machine: Vec<(&[Cmd], &'static str)> = if link.is_some() {
        vec![(&[Cmd::Connect], connect), (&[Cmd::HostGroups], "groups")]
    } else {
        Vec::new()
    };
    let wanted: Vec<(&[Cmd], &'static str)> = match app.selected_row() {
        // Enter connects a machine that is not connected
        Some(Row::Host { .. }) if link.is_some_and(|l| l.needs_connect()) => {
            let mut v: Vec<(&[Cmd], &'static str)> = vec![(&[Cmd::Attach], "connect")];
            v.extend(machine.into_iter().skip(1));
            v.push((&[Cmd::ToggleGroup], "fold"));
            v.push((&[Cmd::Rename], "rename"));
            v
        }
        // Enter folds a machine as it folds a group
        Some(Row::Host { collapsed, .. }) => {
            let mut v: Vec<(&[Cmd], &'static str)> = vec![(
                if *collapsed {
                    &[Cmd::Attach, Cmd::ToggleGroup, Cmd::Expand]
                } else {
                    &[Cmd::Attach, Cmd::ToggleGroup, Cmd::Collapse]
                },
                if *collapsed { "expand" } else { "fold" },
            )];
            v.extend(machine);
            v.push((&[Cmd::Rename], "rename"));
            v
        }
        Some(Row::Group { collapsed, .. }) => {
            let mut v: Vec<(&[Cmd], &'static str)> = vec![
                // Enter folds a group; without it the other folding keys do
                (
                    if *collapsed {
                        &[Cmd::Attach, Cmd::ToggleGroup, Cmd::Expand]
                    } else {
                        &[Cmd::Attach, Cmd::ToggleGroup, Cmd::Collapse]
                    },
                    if *collapsed { "expand" } else { "fold" },
                ),
                (&[Cmd::New], "new session here"),
                (&[Cmd::Rename], "rename group"),
                (&[Cmd::Delete], "delete group"),
            ];
            v.extend(machine);
            v
        }
        Some(Row::Session { host, .. }) => {
            // labelled for what Enter does (offers hides it when refused)
            let attach = app
                .selected_session()
                .is_some_and(|s| app.enter_action(host, s) == EnterAction::Attach);
            let mut v: Vec<(&[Cmd], &'static str)> = vec![
                (
                    &[Cmd::Attach],
                    if attach { "attach" } else { "start+attach" },
                ),
                (&[Cmd::Start], "start"),
                (&[Cmd::Stop], "stop"),
                (&[Cmd::Restart], "restart"),
                (&[Cmd::Ack], "ack"),
                (&[Cmd::New], "new"),
                (&[Cmd::NewChild], "child"),
                (&[Cmd::Fork], "fork"),
                (&[Cmd::ForkOptions], "fork…"),
                (&[Cmd::Rename], "rename"),
                (&[Cmd::Move], "move"),
                (&[Cmd::CopyName], "copy name"),
                (&[Cmd::Delete], "delete"),
            ];
            v.extend(machine);
            v
        }
        None => vec![(&[Cmd::New], "new")],
    };
    wanted
        .into_iter()
        .filter_map(|(cmds, label)| {
            cmds.iter()
                .find(|c| app.keymap.label(**c).is_some() && app.offers(**c))
                .map(|c| (*c, label))
        })
        .collect()
}

/// Every hint the footer would show with room enough, in display order:
/// the selection's actions, the list's, the app's.
pub(super) fn footer_hints(app: &App) -> Vec<Hint> {
    let list = [
        (Cmd::Filter, "filter"),
        (Cmd::NextStatus, "status"),
        (Cmd::NextWaiting, "waiting"),
        (Cmd::ToggleArchived, "archived"),
    ]
    .into_iter()
    .filter(|(c, _)| app.offers(*c))
    .map(|h| (h, Group::List));
    selection_hints(app)
        .into_iter()
        .map(|h| (h, Group::Selection))
        .chain(list)
        .chain(APP_HINTS.into_iter().map(|h| (h, Group::App)))
        .filter_map(|((cmd, label), group)| {
            app.keymap.label(cmd).map(|key| Hint {
                cmd,
                key,
                label,
                group,
                prio: prio(cmd),
            })
        })
        .collect()
}

const APP_HINTS: [(Cmd, &str); 2] = [(Cmd::Keys, "keys"), (Cmd::Quit, "quit")];

/// Gap between two hints of one group, and the group separator.
const GAP: &str = "  ";
const GROUP_SEP: &str = "  │  ";

/// Cells of [`GROUP_SEP`].
const GROUP_SEP_W: usize = 5;

fn hint_width(h: &Hint) -> usize {
    width(&h.key) + 2 + 1 + width(h.label)
}

/// A key cap and its label: in the text colour, the app's (keys, quit) dim
/// as agent-deck's navigation and quit hints at the right edge.
fn push_hint(s: &mut Spans<'static>, key: &str, label: &str, group: Group) {
    s.push(format!(" {key} "), theme::key_chip());
    let style = if group == Group::App {
        theme::secondary()
    } else {
        theme::text()
    };
    s.push(format!(" {label}"), style);
}

/// Cells the hints in `shown` need in a line: a margin at each edge, the
/// hints with their gaps, a separator between groups (also before the
/// right-aligned app group).
fn hints_width(hints: &[Hint], shown: &[bool]) -> usize {
    let mut total = 0;
    let mut last: Option<Group> = None;
    for (h, _) in hints.iter().zip(shown).filter(|(_, s)| **s) {
        total += hint_width(h)
            + match last {
                None => 0,
                Some(g) if g == h.group => GAP.len(),
                Some(_) => GROUP_SEP_W,
            };
        last = Some(h.group);
    }
    if total > 0 { total + 2 } else { 0 }
}

/// The hints that fit in `w` cells: added by importance until the next
/// one does not fit, so the least important ones go first and no hint is
/// ever cut.
pub(super) fn fitting_hints(hints: &[Hint], w: usize) -> Vec<bool> {
    let mut order: Vec<usize> = (0..hints.len()).collect();
    order.sort_by_key(|&i| hints[i].prio);
    let mut shown = vec![false; hints.len()];
    for i in order {
        shown[i] = true;
        if hints_width(hints, &shown) > w {
            shown[i] = false;
            break;
        }
    }
    shown
}

fn hints_line(app: &App, w: usize) -> Line<'static> {
    let hints = footer_hints(app);
    let shown = fitting_hints(&hints, w);
    let mut left = Spans::default();
    let mut right = Spans::default();
    let mut last: Option<Group> = None;
    for (h, _) in hints.iter().zip(&shown).filter(|(_, s)| **s) {
        let side = if h.group == Group::App {
            &mut right
        } else {
            &mut left
        };
        match last {
            None => {}
            Some(g) if g == h.group => side.push(GAP, theme::text()),
            Some(_) => side.push(GROUP_SEP, theme::muted()),
        }
        last = Some(h.group);
        push_hint(side, &h.key, h.label, h.group);
    }
    // The app group (with its separator) sits at the right edge.
    let mut line = Spans::default();
    line.push(" ", theme::text());
    line.extend(left);
    line.pad(w.saturating_sub(line.width + right.width + 1));
    line.extend(right);
    line.clip(w).line()
}

/// A message on the left, the keys and quit hints on the right when there
/// is room.
fn message_line(app: &App, msg: Spans<'static>, w: usize) -> Line<'static> {
    let mut right = Spans::default();
    for (cmd, label) in APP_HINTS {
        if let Some(k) = app.keymap.label(cmd) {
            if right.width > 0 {
                right.push(GAP, theme::text());
            }
            push_hint(&mut right, &k, label, Group::App);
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
    render_rule(f, a);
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

/// The rule between the panes and the footer: full width, in the colour of
/// the other rules, with the divider ending on it.
fn render_rule(f: &mut Frame<'_>, a: &Areas) {
    let Some(r) = a.rule else {
        return;
    };
    let buf = f.buffer_mut();
    for x in r.x..r.x + r.width {
        let junction = a.divider.is_some_and(|d| d.x == x);
        buf[(x, r.y)]
            .set_symbol(if junction { "┴" } else { "─" })
            .set_style(theme::muted());
    }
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

/// The one-line recover banner, when sessions are waiting to be recovered
/// (on this machine, or on another one whose rows are live: then it says
/// where, "3 here, 2 on nugget").
pub fn recover_banner(app: &App) -> Option<String> {
    let n = app.recover_total();
    if n == 0 {
        return None;
    }
    if let Some(at) = app.recover_where() {
        let s = if n == 1 { "session" } else { "sessions" };
        let press = app
            .keymap
            .label(Cmd::Recover)
            .map(|k| format!(" — press {k} to recover"))
            .unwrap_or_default();
        return Some(format!("⚠ {n} {s} to recover ({at}){press}"));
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
    Some(if app.local.recover.after_server_exit {
        format!("⚠ {n} {s} {were} running before the last server exit{press}")
    } else {
        format!("⚠ {n} {s} {were} meant to be running but died{press}")
    })
}
