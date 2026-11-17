//! The palette: every style the TUI chrome is drawn with.
//!
//! Only the terminal's own ANSI palette and modifiers are used — never RGB
//! or 256-colour indices — so the UI follows the terminal theme. Within
//! that palette only colours that read on both dark and light backgrounds
//! are used: the six hues, `DarkGray` (decoration and secondary text only)
//! and the default foreground. `Black`, `White`, `Gray` and the bright
//! variants are avoided (each vanishes on one kind of background).
//!
//! Nothing essential relies on colour (or on `DarkGray`) alone: statuses
//! differ by glyph, emphasis uses bold, selections and chips use reverse
//! video. Pane previews keep the colours of the captured pane.

use ratatui::style::{Color, Modifier, Style};

use crate::core::model::Status;

/// The accent: app name, section titles, group names, key chips.
pub const ACCENT: Color = Color::Blue;

/// Every foreground colour the chrome may use (see the module docs).
pub const ALLOWED_FG: [Color; 8] = [
    Color::Reset,
    Color::Red,
    Color::Green,
    Color::Yellow,
    Color::Blue,
    Color::Magenta,
    Color::Cyan,
    Color::DarkGray,
];

pub fn glyph(s: Status) -> &'static str {
    match s {
        Status::Starting => "◌",
        Status::Running => "●",
        Status::Waiting => "◐",
        Status::Idle => "○",
        Status::Stopped => "■",
        Status::Error => "✕",
    }
}

pub fn status_color(s: Status) -> Color {
    match s {
        Status::Starting => Color::Cyan,
        Status::Running => Color::Green,
        Status::Waiting => Color::Yellow,
        Status::Idle => Color::Reset,
        Status::Stopped => Color::DarkGray,
        Status::Error => Color::Red,
    }
}

/// Statuses that need the user: drawn bold everywhere.
pub fn needs_attention(s: Status) -> bool {
    matches!(s, Status::Waiting | Status::Error)
}

/// Glyph and status word.
pub fn status_style(s: Status) -> Style {
    let st = Style::new().fg(status_color(s));
    if needs_attention(s) {
        st.add_modifier(Modifier::BOLD)
    } else {
        st
    }
}

/// Plain text in the terminal's default colours.
pub fn text() -> Style {
    Style::new()
}

/// Chrome only: rules, tree guides, separators, empty chips. `DarkGray`
/// is very faint in some themes, so text never uses it.
pub fn muted() -> Style {
    Style::new().fg(Color::DarkGray)
}

/// Secondary text (status details, timings, placeholders): the default
/// colour, faint. Faint scales with the theme's own contrast, so it stays
/// readable where `DarkGray` would not; never the only carrier of
/// something essential.
pub fn secondary() -> Style {
    Style::new().add_modifier(Modifier::DIM)
}

/// Section titles, the app name, group names.
pub fn heading() -> Style {
    Style::new().fg(ACCENT).add_modifier(Modifier::BOLD)
}

/// A key named inside a sentence ("Press n to create one.").
pub fn key() -> Style {
    Style::new().fg(ACCENT).add_modifier(Modifier::BOLD)
}

/// A key cap in the footer and in action lists.
pub fn key_chip() -> Style {
    Style::new()
        .fg(ACCENT)
        .add_modifier(Modifier::REVERSED | Modifier::BOLD)
}

/// A label chip in colour `c` (reverse video: the chip is filled with `c`,
/// the text takes the terminal background, so it reads in any theme).
pub fn chip(c: Color) -> Style {
    Style::new().fg(c).add_modifier(Modifier::REVERSED)
}

/// Colour of a tool name: Claude and shells are told apart at a glance.
pub fn tool_color(tool: &str) -> Color {
    match tool {
        "claude" => Color::Magenta,
        "shell" => Color::Cyan,
        _ => Color::Blue,
    }
}

pub fn error() -> Style {
    Style::new().fg(Color::Red).add_modifier(Modifier::BOLD)
}

pub fn warn() -> Style {
    Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD)
}

pub fn ok() -> Style {
    Style::new().fg(Color::Green)
}

/// An action in progress ("stopping…").
pub fn busy() -> Style {
    Style::new().fg(Color::Magenta)
}

/// The selection marker in the list's left gutter.
pub fn marker() -> Style {
    Style::new().fg(ACCENT).add_modifier(Modifier::BOLD)
}

/// `style` inside the selection bar: reverse video in the default colours
/// (maximum contrast in every theme); bold and italic survive.
pub fn in_bar(style: Style) -> Style {
    let keep = style.add_modifier & (Modifier::BOLD | Modifier::ITALIC);
    Style::new().add_modifier(keep | Modifier::REVERSED)
}
