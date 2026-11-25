//! The notification screen: the sounds and the desktop popup for finished
//! turns, input requests and errors (`[notify]`), changed with ←/→ and
//! saved at once.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Modifier;
use ratatui::text::Line;
use ratatui::widgets::Paragraph;

use super::{Spans, popup_for, popup_inner_width};
use crate::core::notify::NotifyEvent;
use crate::tui::app::{App, Level, NotifyRow, NotifyView, seconds};
use crate::tui::keys::Cmd;
use crate::tui::text::fit;
use crate::tui::theme;

/// Widest popup.
const MAX_W: u16 = 80;

pub(super) fn render(app: &App, f: &mut Frame<'_>, area: Rect, v: &NotifyView) {
    let w = MAX_W.min(area.width);
    let iw = usize::from(popup_inner_width(w));
    let (rows, sel_line) = setting_rows(app, v, iw);
    let want = u16::try_from(rows.len() + 4).unwrap_or(u16::MAX);
    let inner = popup_for(f, area, (w, want), "Notifications", theme::Popup::Plain);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let iw = usize::from(inner.width);
    let ih = usize::from(inner.height);
    let bottom = match ih {
        0..=1 => ih,
        2..=4 => 2,
        _ => 3,
    };
    let rows_h = ih - bottom;
    let scroll = if rows.len() <= rows_h {
        0
    } else {
        sel_line.saturating_sub(rows_h / 2).min(rows.len() - rows_h)
    };
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(ih);
    lines.extend(rows.into_iter().skip(scroll).take(rows_h));
    while lines.len() < rows_h {
        lines.push(Line::from(""));
    }
    let tail = [status_line(app, v, iw), hints_line(app, iw)];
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

/// What a row is set to, as the screen shows it.
pub fn value_text(app: &App, row: NotifyRow) -> String {
    let n = &app.notify;
    let on = |b: bool| if b { "on" } else { "off" }.to_string();
    match row {
        NotifyRow::Sound => App::notify_sound_label(Some(&n.sound)),
        NotifyRow::InputSound => App::notify_sound_label(n.input_sound.as_deref()),
        NotifyRow::Volume => format!("{}%", n.volume),
        NotifyRow::Desktop => on(n.desktop),
        NotifyRow::Timeout => seconds(n.timeout_ms),
        NotifyRow::OnDone => on(n.events.contains(&row.event())),
        NotifyRow::OnInput => on(n.events.contains(&row.event())),
        NotifyRow::OnError => on(n.events.contains(&row.event())),
        NotifyRow::WhenAttached => on(n.when_attached),
    }
}

/// Whether the row's setting has no effect right now (shown faint).
fn inert(app: &App, row: NotifyRow) -> bool {
    match row {
        NotifyRow::Timeout => !app.notify.desktop,
        NotifyRow::Volume => NotifyEvent::ALL
            .iter()
            .all(|e| app.notify.sound_for(*e).is_none()),
        _ => false,
    }
}

/// The section titles and one line per setting; the line of the selected
/// one.
fn setting_rows(app: &App, v: &NotifyView, w: usize) -> (Vec<Line<'static>>, usize) {
    let mut out = Vec::new();
    let mut sel_line = 0;
    let label_w = if w >= 60 { 28 } else { (w / 2).max(6) };
    let mut section = "";
    for (i, row) in NotifyRow::ALL.iter().copied().enumerate() {
        if row.section() != section {
            section = row.section();
            if !out.is_empty() {
                out.push(Line::from(""));
            }
            let mut t = Spans::default();
            t.push(format!(" {section} "), theme::popup_heading());
            t.push(" ", theme::text());
            t.push("─".repeat(w.saturating_sub(t.width)), theme::muted());
            out.push(t.clip(w).line());
        }
        let selected = i == v.selected;
        if selected {
            sel_line = out.len();
        }
        out.push(setting_row(app, row, selected, label_w, w));
    }
    (out, sel_line)
}

fn setting_row(
    app: &App,
    row: NotifyRow,
    selected: bool,
    label_w: usize,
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
    s.push(fit(row.label(), label_w), bar(theme::text()));
    s.push("  ", bar(theme::text()));
    let value = value_text(app, row);
    let style = if inert(app, row) {
        theme::secondary().add_modifier(Modifier::ITALIC)
    } else {
        theme::text().add_modifier(Modifier::BOLD)
    };
    if selected {
        s.push("◂ ", bar(theme::secondary()));
        s.push(value, bar(style));
        s.push(" ▸", bar(theme::secondary()));
    } else {
        s.push("  ", theme::text());
        s.push(value, style);
    }
    s.pad_styled(w.saturating_sub(s.width), bar(theme::text()));
    s.clip(w).line()
}

/// What the last key did, or what the selected setting means.
fn status_line(app: &App, v: &NotifyView, w: usize) -> Line<'static> {
    let mut s = Spans::default();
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
            s.push(v.row().help(), theme::text());
            if matches!(v.row(), NotifyRow::Sound | NotifyRow::InputSound)
                && app.settings.sounds.is_empty()
            {
                s.push(
                    "  No sounds found: put files into <config dir>/sounds/.",
                    theme::warn(),
                );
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

fn hints_line(app: &App, w: usize) -> Line<'static> {
    let mut s = Spans::default();
    s.push(" ", theme::text());
    chip(&mut s, "↑↓", "move");
    chip(&mut s, "←→", "change");
    chip(&mut s, "⏎", "play / toggle");
    chip(&mut s, "t", "test");
    let close = match app.keymap.label(Cmd::Notify) {
        Some(k) => format!("Esc/{k}"),
        None => "Esc".into(),
    };
    chip(&mut s, &close, "close");
    s.clip(w).line()
}
