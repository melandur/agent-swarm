//! The keybinding screen: every action with its keys (unbound ones too,
//! this is where they can be bound again), the problems with `[keys]`, and
//! the screen's own keys.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::Line;
use ratatui::widgets::Paragraph;

use super::{Spans, popup_for, popup_inner_width, push_warning};
use crate::tui::app::{App, KeysState, KeysView, Level};
use crate::tui::keys::{self, ANSWER_NO, ANSWER_YES, CAPTURE_CANCEL, Cmd, ScreenCmd, Section};
use crate::tui::text::{fit, truncate, width};
use crate::tui::theme;

/// Widest popup.
const MAX_W: u16 = 90;
/// Problems listed at most (the rest: `agent-swarm doctor`).
const MAX_PROBLEMS: usize = 3;

pub(super) fn render(app: &App, f: &mut Frame<'_>, area: Rect, v: &KeysView) {
    // Leave the header and footer lines visible where there is room: the
    // hints there change as soon as a key is rebound.
    let outer = if area.height >= 12 {
        Rect {
            y: area.y + 1,
            height: area.height - 2,
            ..area
        }
    } else {
        area
    };
    let w = MAX_W.min(outer.width);
    let iw = usize::from(popup_inner_width(w));
    let (rows, sel_line) = action_rows(app, v, iw);
    let problems = app.keymap.problems();
    let problem_lines = if problems.is_empty() {
        0
    } else {
        1 + problems.len().min(MAX_PROBLEMS) + usize::from(problems.len() > MAX_PROBLEMS)
    };
    let want = u16::try_from(problem_lines + rows.len() + 3).unwrap_or(u16::MAX);
    let inner = popup_for(f, outer, (w, want), "Key bindings", theme::Popup::Plain);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let iw = usize::from(inner.width);
    let ih = usize::from(inner.height);
    // The bottom lines (how to leave) first, then the problems, then rows.
    let bottom = match ih {
        0..=1 => ih,
        2..=4 => 2,
        _ => 3,
    };
    let room = ih - bottom;
    let shown_problems = problem_lines.min(room.saturating_sub(rows.len().min(3)));
    let rows_h = room - shown_problems;

    let mut lines: Vec<Line<'static>> = Vec::with_capacity(ih);
    lines.extend(problem_block(app, iw, shown_problems));
    let scroll = if rows.len() <= rows_h {
        0
    } else {
        sel_line.saturating_sub(rows_h / 2).min(rows.len() - rows_h)
    };
    lines.extend(rows.into_iter().skip(scroll).take(rows_h));
    while lines.len() < ih - bottom {
        lines.push(Line::from(""));
    }
    let tail = [status_line(app, v, iw), hints_line(app, v, iw)];
    match bottom {
        0 => {}
        1 => lines.push(tail[0].clone()),
        2 => lines.extend(tail),
        _ => {
            lines.push(Line::from(""));
            lines.extend(tail);
        }
    }
    f.render_widget(Paragraph::new(lines), inner);
}

/// "⚠ 2 problems in [keys]:" and the first ones, in at most `n` lines.
fn problem_block(app: &App, w: usize, n: usize) -> Vec<Line<'static>> {
    let problems = app.keymap.problems();
    if n == 0 || problems.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(n);
    let mut head = Spans::default();
    let what = if problems.len() == 1 {
        "1 problem".to_string()
    } else {
        format!("{} problems", problems.len())
    };
    push_warning(
        &mut head,
        &format!("⚠ {what} in [keys] of the config file:"),
    );
    out.push(head.clip(w).line());
    let listed = problems.len().min(MAX_PROBLEMS).min(n - 1);
    for p in &problems[..listed] {
        let mut s = Spans::default();
        s.push("  ", theme::text());
        s.push(p.clone(), theme::text());
        out.push(s.clip(w).line());
    }
    if out.len() < n && listed < problems.len() {
        let mut s = Spans::default();
        s.push(
            format!(
                "  +{} more: `agent-swarm doctor` lists them all",
                problems.len() - listed
            ),
            theme::secondary(),
        );
        out.push(s.clip(w).line());
    }
    out
}

/// The section titles and one row per action; the line of the selected one.
fn action_rows(app: &App, v: &KeysView, w: usize) -> (Vec<Line<'static>>, usize) {
    let mut out = Vec::with_capacity(keys::ACTIONS.len() + 2 * Section::ALL.len());
    let mut sel_line = 0;
    let label_w = if w >= 70 { 28 } else { (w / 3).max(6) };
    let id_w = if w >= 60 {
        keys::ACTIONS.iter().map(|d| d.id.len()).max().unwrap_or(0) + 2
    } else {
        0
    };
    for section in Section::ALL {
        let mut listed = keys::ACTIONS
            .iter()
            .enumerate()
            .filter(|(_, d)| d.cmd.section() == section && app.action_listed(d.cmd))
            .peekable();
        if listed.peek().is_none() {
            continue;
        }
        // An empty line sets the sections apart.
        if !out.is_empty() {
            out.push(Line::from(""));
        }
        let mut t = Spans::default();
        t.push(format!(" {} ", section.title()), theme::popup_heading());
        t.push(" ", theme::text());
        t.push("─".repeat(w.saturating_sub(t.width)), theme::muted());
        out.push(t.clip(w).line());
        for (i, d) in listed {
            let selected = i == v.selected;
            if selected {
                sel_line = out.len();
            }
            out.push(action_row(app, d.cmd, selected, label_w, id_w, w));
        }
    }
    (out, sel_line)
}

fn action_row(
    app: &App,
    cmd: Cmd,
    selected: bool,
    label_w: usize,
    id_w: usize,
    w: usize,
) -> Line<'static> {
    let bar = |s: ratatui::style::Style| {
        if selected { theme::in_bar(s) } else { s }
    };
    let mut s = Spans::default();
    s.push(
        if selected { theme::MARKER } else { " " },
        if selected {
            theme::marker()
        } else {
            theme::text()
        },
    );
    s.push(" ", bar(theme::text()));
    s.push(fit(cmd.label(), label_w), bar(theme::text()));
    s.push("   ", bar(theme::text()));
    // The keys as text in the key colour (no key caps: only the hint line
    // has those), a space apart.
    let keys = app.keymap.keys(cmd);
    let keys_w = w.saturating_sub(s.width + id_w);
    let mut list = Spans::default();
    if keys.is_empty() {
        list.push(
            "unbound",
            bar(theme::secondary().add_modifier(Modifier::ITALIC)),
        );
    }
    for k in keys {
        let label = k.label();
        let gap = usize::from(list.width > 0);
        // (a column stays free before the name)
        if list.width + gap + width(&label) + 1 > keys_w {
            break;
        }
        if gap > 0 {
            list.push(" ", bar(theme::text()));
        }
        list.push(label, bar(theme::key()));
    }
    let list = list.clip(keys_w);
    let pad = keys_w.saturating_sub(list.width);
    s.extend(list);
    s.pad_styled(pad, bar(theme::text()));
    if id_w > 0 {
        // The name in [keys]; a star when it differs from the default.
        let mark = if app.keymap.is_custom(cmd) { "* " } else { "" };
        let id = format!("{mark}{}", cmd.id());
        let id = truncate(&id, id_w - 1).into_owned();
        s.pad_styled(id_w - 1 - width(&id), bar(theme::text()));
        s.push(id, bar(theme::secondary()));
        s.push(" ", bar(theme::text()));
    }
    s.clip(w).line()
}

/// What the screen waits for, or what the last key did. While it waits
/// for a key or asks a question the line is filled (accent, warning), so
/// the state cannot be missed.
fn status_line(app: &App, v: &KeysView, w: usize) -> Line<'static> {
    let label = v.cmd().label();
    let bold = theme::text().add_modifier(Modifier::BOLD);
    let mut s = Spans::default();
    let filled = |text: String, warn: bool| {
        let style = theme::prompt(warn);
        let mut s = Spans::default();
        s.push(format!(" {text}"), style);
        s.pad_styled(w.saturating_sub(s.width), style);
        s.clip(w).line()
    };
    match v.state {
        KeysState::Capture { add } => {
            let what = if add {
                format!("Press a key to add to '{label}'")
            } else {
                format!("Press the new key for '{label}'")
            };
            let cancel = keys::fixed_label(&[CAPTURE_CANCEL]);
            return filled(format!("{what} ({cancel} cancels)"), false);
        }
        KeysState::Conflict { key, owner, .. } => {
            return filled(
                format!(
                    "⚠ {} is bound to '{}'. Move it to '{label}'?",
                    key.label(),
                    owner.label()
                ),
                true,
            );
        }
        KeysState::ResetAll => {
            return filled("⚠ Reset every key to its default?".into(), true);
        }
        KeysState::Browse => {
            s.push(" ", theme::text());
            match &v.notice {
                Some((text, level)) => {
                    let style = match level {
                        Level::Info => theme::text(),
                        Level::Ok => theme::ok(),
                        Level::Error => theme::error(),
                    };
                    s.push(text.clone(), style);
                }
                None => {
                    // Any key that is not one of the screen's own binds.
                    s.push(format!("Press a key to bind it to '{label}'."), bold);
                    s.push(
                        format!(
                            "  Detach from an attached session with {} ([tmux] detach_key).",
                            app.settings.detach_key
                        ),
                        theme::secondary(),
                    );
                }
            }
        }
    }
    s.clip(w).line()
}

fn chip(s: &mut Spans<'static>, key: &str, what: &str) {
    if s.width > 1 {
        s.push("  ", theme::text());
    }
    s.push(format!(" {key} "), theme::key_chip());
    s.push(format!(" {what}"), theme::text());
}

/// The keys the screen takes right now.
fn hints_line(app: &App, v: &KeysView, w: usize) -> Line<'static> {
    let mut s = Spans::default();
    s.push(" ", theme::text());
    let all = |names: &[&str]| -> String {
        names
            .iter()
            .map(|n| keys::fixed_label(&[n]))
            .collect::<Vec<_>>()
            .join("/")
    };
    match v.state {
        KeysState::Browse => {
            let first = |c: ScreenCmd| {
                keys::SCREEN_KEYS
                    .iter()
                    .find(|(sc, _, _)| *sc == c)
                    .map(|(_, names, what)| (keys::fixed_label(names), *what))
            };
            if let (Some((up, _)), Some((down, _))) = (first(ScreenCmd::Up), first(ScreenCmd::Down))
            {
                chip(&mut s, &format!("{up}{down}"), "move");
            }
            for c in [
                ScreenCmd::Set,
                ScreenCmd::Add,
                ScreenCmd::Unbind,
                ScreenCmd::Reset,
                ScreenCmd::ResetAll,
                ScreenCmd::Close,
            ] {
                if let Some((mut k, what)) = first(c) {
                    // the key that opened the screen closes it too
                    if let Some(open) = app
                        .keymap
                        .label(Cmd::Keys)
                        .filter(|_| c == ScreenCmd::Close)
                    {
                        k = format!("{k}/{open}");
                    }
                    chip(&mut s, &k, what);
                }
            }
        }
        KeysState::Capture { .. } => {
            chip(&mut s, &keys::fixed_label(&[CAPTURE_CANCEL]), "cancel");
        }
        KeysState::Conflict { .. } => {
            chip(&mut s, &all(&ANSWER_YES), "move it");
            chip(&mut s, &all(&ANSWER_NO), "keep it");
        }
        KeysState::ResetAll => {
            chip(&mut s, &all(&ANSWER_YES), "reset all");
            chip(&mut s, &all(&ANSWER_NO), "keep");
        }
    }
    s.clip(w).line()
}
