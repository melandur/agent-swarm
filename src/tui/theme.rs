//! The palette: every style the TUI chrome is drawn with.
//!
//! A theme is a [`Palette`] value, picked once at start from `[tui] theme`
//! and the environment ([`choose`]); [`apply`] installs it for the frame
//! being drawn and every style function below reads it. Views never name
//! a colour themselves.
//!
//! * `agent-deck` (the default): agent-deck's dark theme, Tokyo Night in
//!   24-bit colour, drawn on its own background (popups on a lighter
//!   surface), with agent-deck's roles: accent-blue headings, key chips and
//!   selection bar, cyan group names, status colours on the glyphs and on
//!   counted statuses, orange Claude (and the header logo's middle dot),
//!   titles bold while a session works or waits and underlined after an
//!   error, hints in italics. Text has a WCAG contrast of at least 4.5 on
//!   what it is drawn on; only decoration (rules, separators), status
//!   glyphs and the header logo's dots use the dimmer colours, as in
//!   agent-deck.
//! * `terminal`: only the terminal's own ANSI palette and modifiers — never
//!   RGB or 256-colour indices, no background — so the UI follows the
//!   terminal theme. Within that palette only colours that read on both
//!   dark and light backgrounds are used: the six hues, `DarkGray`
//!   (decoration and secondary text only) and the default foreground.
//!   `Black`, `White`, `Gray` and the bright variants are avoided (each
//!   vanishes on one kind of background). Selections and chips use reverse
//!   video.
//!
//! `NO_COLOR` and terminals that do not advertise 24-bit colour get the
//! `terminal` theme. Nothing essential relies on colour alone: statuses
//! differ by glyph, emphasis uses bold, the selection is a bar (reverse
//! video in the `terminal` theme).
//! Pane previews keep the colours of the captured pane.

use std::cell::Cell;

use ratatui::style::{Color, Modifier, Style};

use crate::core::model::Status;
use crate::tui::rows::status_index;

/// `[tui] theme`: the colours the TUI is drawn with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Theme {
    /// agent-deck's dark theme (Tokyo Night, 24-bit colour).
    #[default]
    AgentDeck,
    /// The terminal's own palette and background.
    Terminal,
}

impl Theme {
    pub const ALL: [Theme; 2] = [Theme::AgentDeck, Theme::Terminal];

    /// The name in `[tui] theme`.
    pub fn name(self) -> &'static str {
        match self {
            Theme::AgentDeck => "agent-deck",
            Theme::Terminal => "terminal",
        }
    }

    pub fn from_name(name: &str) -> Option<Theme> {
        Theme::ALL.into_iter().find(|t| t.name() == name)
    }

    pub fn palette(self) -> &'static Palette {
        match self {
            Theme::AgentDeck => &AGENT_DECK,
            Theme::Terminal => &TERMINAL,
        }
    }

    /// What it looks like, in a few words (`doctor`).
    pub fn describe(self) -> &'static str {
        match self {
            Theme::AgentDeck => "Tokyo Night in 24-bit colour, on its own background",
            Theme::Terminal => "the terminal's own palette and background",
        }
    }
}

/// The theme the TUI draws with, from `[tui] theme` and the environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    /// What the TUI draws with.
    pub theme: Theme,
    /// What `[tui] theme` asks for (the default when it names no theme).
    pub wanted: Theme,
    /// Why `theme` is not `wanted`.
    pub fallback: Option<&'static str>,
    /// `[tui] theme` names no theme (never fatal: the default applies).
    pub problem: Option<String>,
}

impl Choice {
    /// One line for `doctor`.
    pub fn summary(&self) -> String {
        match self.fallback {
            None => format!("{}: {}", self.theme.name(), self.theme.describe()),
            Some(why) => format!(
                "{} instead of {}: {why}",
                self.theme.name(),
                self.wanted.name()
            ),
        }
    }
}

/// Pick the theme: `value` is `[tui] theme` (a name that is no theme is a
/// problem, and the default applies); `NO_COLOR` and a terminal that does
/// not advertise 24-bit colour (`COLORTERM` other than `truecolor` or
/// `24bit`) get `terminal` instead of a theme in RGB.
pub fn choose(value: &str, no_color: bool, colorterm: Option<&str>) -> Choice {
    let (wanted, problem) = match Theme::from_name(value) {
        Some(t) => (t, None),
        None => {
            let names: Vec<&str> = Theme::ALL.iter().map(|t| t.name()).collect();
            let default = Theme::default();
            let problem = format!(
                "[tui] theme: unknown theme '{value}' (expected {}); using '{}'",
                names.join(" or "),
                default.name()
            );
            (default, Some(problem))
        }
    };
    let truecolor = colorterm
        .is_some_and(|v| v.eq_ignore_ascii_case("truecolor") || v.eq_ignore_ascii_case("24bit"));
    let fallback = if wanted == Theme::Terminal {
        None
    } else if no_color {
        Some("NO_COLOR is set")
    } else if wanted.palette().rgb && !truecolor {
        Some("the terminal does not advertise 24-bit colour (COLORTERM is not truecolor or 24bit)")
    } else {
        None
    };
    Choice {
        theme: if fallback.is_some() {
            Theme::Terminal
        } else {
            wanted
        },
        wanted,
        fallback,
        problem,
    }
}

/// [`choose`] with this process's `NO_COLOR` and `COLORTERM`.
pub fn choose_from_env(value: &str) -> Choice {
    let colorterm = std::env::var("COLORTERM").ok();
    choose(value, crate::core::util::no_color(), colorterm.as_deref())
}

/// The kinds of popup, by what they are for: the frame's colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Popup {
    /// A prompt, the keybinding screen.
    Plain = 0,
    /// The new-session form.
    Create = 1,
    /// A question.
    Confirm = 2,
    /// A question about deleting something.
    Danger = 3,
}

/// Every role of a theme. The style functions below read the palette of
/// the frame being drawn ([`apply`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Palette {
    /// Uses 24-bit colour (needs a terminal that advertises it).
    pub rgb: bool,
    /// The whole frame, before anything is drawn on it.
    pub base: Style,
    /// The whole area of a popup.
    pub surface: Style,
    pub text: Style,
    /// Status details, timings, placeholders, hints.
    pub secondary: Style,
    /// Decoration: rules, separators, the divider.
    pub muted: Style,
    /// The list's tree guides.
    pub guide: Style,
    /// Zero counts on the filter chips; "not running".
    pub faint: Style,
    /// The app name, the section titles, the preview's title.
    pub heading: Style,
    /// Group names, the keybinding screen's sections.
    pub section: Style,
    /// A group's `▾`/`▸`.
    pub expander: Style,
    /// The `-g` group in the header.
    pub scope: Style,
    /// A key named in a sentence.
    pub key: Style,
    /// A key cap.
    pub key_chip: Style,
    /// A key cap in the selection bar.
    pub key_chip_in_bar: Style,
    /// The selection marker.
    pub marker: Style,
    /// The selection bar (what is in it keeps only bold and italic).
    pub bar: Style,
    /// The text of a chip filled with a colour; `None`: reverse video in
    /// the chip's colour (the text takes the terminal background).
    pub chip_text: Option<Color>,
    /// Added to a filter chip that has sessions.
    pub chip_fill: Style,
    /// The active filter chip: "All", then per status ([`status_index`]).
    pub chip_all: Color,
    pub chip_status: [Color; 6],
    /// Status glyphs, per status ([`status_index`]).
    pub status: [Color; 6],
    /// A status counted, glyph and count ("● 2", "◉ 2"; the count is text):
    /// the header's counts, the filter chips', a group's.
    pub status_count: [Color; 6],
    /// A status named in words, per status ([`status_index`]).
    pub status_label: [Style; 6],
    /// A status named after a title (the preview's): quieter than the
    /// title, the quiet statuses (idle, stopped) dim.
    pub status_badge: [Style; 6],
    /// The header logo's own colour, its middle dot ([`LogoRole::Logo`]).
    pub logo: Color,
    pub error: Style,
    /// An error message in a dialog or the preview.
    pub error_text: Style,
    pub warn: Style,
    pub ok: Style,
    pub busy: Style,
    /// Tool names with their own colour; others get `other_tool`.
    pub tools: &'static [(&'static str, Color)],
    pub other_tool: Color,
    /// The preview's tool chip; `None`: in the tool's colour.
    pub tool_chip: Option<Color>,
    pub group_chip: Color,
    /// Popup frames and titles, per [`Popup`].
    pub popup_border: [Style; 4],
    pub popup_title: [Style; 4],
    /// Everything behind an open popup: replaces each cell's colours and
    /// modifiers, so the popup is the one layer in full colour.
    pub backdrop: Style,
    /// An editable field of a dialog (filled across its width), the
    /// focused one, and the placeholder of an empty one (patched onto the
    /// field: told apart from typed text).
    pub input: Style,
    pub input_focused: Style,
    pub placeholder: Style,
    /// A dialog field's label; the focused field's label and its marker.
    pub field_label: Style,
    pub field_label_focused: Style,
    /// A section heading inside a popup (the keybinding screen's).
    pub popup_heading: Style,
    /// The keybinding screen's prompt line while it waits for a key, and
    /// while it asks a question (filled across the line).
    pub prompt: Style,
    pub prompt_warn: Style,
}

/// Tokyo Night, as agent-deck's dark theme uses it.
pub mod tokyo_night {
    use ratatui::style::Color;

    pub const BG: Color = Color::from_u32(0x1a1b26);
    pub const SURFACE: Color = Color::from_u32(0x24283b);
    pub const SURFACE_DARK: Color = Color::from_u32(0x16161e);
    /// Tokyo Night's selection blue: the focused field of a dialog.
    pub const SELECTION: Color = Color::from_u32(0x2e3c64);
    pub const BORDER: Color = Color::from_u32(0x414868);
    pub const TEXT: Color = Color::from_u32(0xc0caf5);
    pub const TEXT_SECONDARY: Color = Color::from_u32(0xa9b1d6);
    pub const DIM: Color = Color::from_u32(0x787c99);
    pub const ACCENT: Color = Color::from_u32(0x7aa2f7);
    pub const PURPLE: Color = Color::from_u32(0xbb9af7);
    pub const CYAN: Color = Color::from_u32(0x7dcfff);
    pub const GREEN: Color = Color::from_u32(0x9ece6a);
    pub const YELLOW: Color = Color::from_u32(0xe0af68);
    pub const ORANGE: Color = Color::from_u32(0xff9e64);
    pub const RED: Color = Color::from_u32(0xf7768e);
}

const fn fg(c: Color) -> Style {
    Style::new().fg(c)
}

const fn bold(c: Color) -> Style {
    Style::new().fg(c).add_modifier(Modifier::BOLD)
}

/// The terminal's own palette (see the module docs).
pub static TERMINAL: Palette = {
    let plain = Style::new();
    let status = [
        Color::Cyan,
        Color::Green,
        Color::Yellow,
        Color::Reset,
        Color::DarkGray,
        Color::Red,
    ];
    Palette {
        rgb: false,
        base: plain,
        surface: plain,
        text: plain,
        secondary: plain.add_modifier(Modifier::DIM),
        muted: fg(Color::DarkGray),
        guide: fg(Color::DarkGray),
        faint: fg(Color::DarkGray),
        heading: bold(Color::Blue),
        section: bold(Color::Blue),
        expander: bold(Color::Blue),
        scope: fg(Color::Cyan),
        key: bold(Color::Blue),
        key_chip: bold(Color::Blue).add_modifier(Modifier::REVERSED),
        key_chip_in_bar: bold(Color::Blue).add_modifier(Modifier::REVERSED),
        marker: bold(Color::Blue),
        bar: plain.add_modifier(Modifier::REVERSED),
        chip_text: None,
        chip_fill: plain,
        chip_all: Color::Reset,
        chip_status: [Color::Reset; 6],
        status,
        status_count: status,
        status_label: [plain; 6],
        // the default colour, the quiet statuses faint (as secondary text)
        status_badge: [
            plain,
            plain,
            plain,
            plain.add_modifier(Modifier::DIM),
            plain.add_modifier(Modifier::DIM),
            plain,
        ],
        // ANSI has no orange
        logo: Color::Yellow,
        error: bold(Color::Red),
        error_text: fg(Color::Red),
        warn: bold(Color::Yellow),
        ok: fg(Color::Green),
        busy: fg(Color::Magenta),
        tools: &[("claude", Color::Magenta), ("shell", Color::Cyan)],
        other_tool: Color::Blue,
        tool_chip: None,
        group_chip: Color::Cyan,
        popup_border: [
            fg(Color::Blue),
            fg(Color::Green),
            fg(Color::Yellow),
            fg(Color::Red),
        ],
        popup_title: [plain.add_modifier(Modifier::BOLD); 4],
        // ANSI has no fills: dim behind a popup, underlined fields, the
        // focused one in reverse video
        backdrop: plain.add_modifier(Modifier::DIM),
        input: plain.add_modifier(Modifier::UNDERLINED),
        input_focused: plain.add_modifier(Modifier::REVERSED),
        placeholder: plain.add_modifier(Modifier::DIM.union(Modifier::ITALIC)),
        field_label: plain,
        field_label_focused: bold(Color::Blue),
        popup_heading: bold(Color::Blue).add_modifier(Modifier::UNDERLINED),
        prompt: bold(Color::Blue).add_modifier(Modifier::REVERSED),
        prompt_warn: bold(Color::Yellow).add_modifier(Modifier::REVERSED),
    }
};

/// agent-deck's dark theme (see the module docs). Where agent-deck draws
/// text in its dim colours (stopped, versions, hints) the secondary text
/// colour is used instead, for contrast.
pub static AGENT_DECK: Palette = {
    use tokyo_night::*;
    Palette {
        rgb: true,
        base: Style::new().fg(TEXT).bg(BG),
        surface: Style::new().fg(TEXT).bg(SURFACE),
        text: fg(TEXT),
        secondary: fg(TEXT_SECONDARY),
        muted: fg(BORDER),
        guide: fg(TEXT),
        faint: fg(TEXT_SECONDARY),
        heading: bold(ACCENT),
        section: bold(CYAN),
        expander: fg(TEXT),
        scope: bold(PURPLE),
        key: bold(ACCENT),
        key_chip: bold(BG).bg(ACCENT),
        key_chip_in_bar: bold(ACCENT).bg(SURFACE_DARK),
        marker: bold(ACCENT),
        bar: Style::new().fg(BG).bg(ACCENT),
        chip_text: Some(BG),
        chip_fill: Style::new().bg(SURFACE),
        chip_all: ACCENT,
        // starting, running, waiting, idle, stopped, error
        chip_status: [YELLOW, GREEN, YELLOW, TEXT_SECONDARY, TEXT_SECONDARY, RED],
        status: [YELLOW, GREEN, YELLOW, DIM, DIM, RED],
        // agent-deck draws a counted status ("● 2 running", "○ 24") in one
        // colour, glyph included, idle in the text colour
        status_count: [YELLOW, GREEN, YELLOW, TEXT, TEXT_SECONDARY, RED],
        status_label: [
            fg(YELLOW),
            fg(GREEN),
            fg(YELLOW),
            fg(TEXT),
            fg(TEXT_SECONDARY),
            fg(RED),
        ],
        // after the preview's title agent-deck dims idle and stopped
        status_badge: [
            fg(YELLOW),
            fg(GREEN),
            fg(YELLOW),
            fg(TEXT_SECONDARY),
            fg(TEXT_SECONDARY),
            fg(RED),
        ],
        logo: ORANGE,
        error: bold(RED),
        error_text: fg(RED),
        warn: bold(YELLOW),
        ok: fg(GREEN),
        busy: fg(PURPLE),
        tools: &[
            ("claude", ORANGE),
            ("shell", TEXT),
            ("gemini", PURPLE),
            ("codex", CYAN),
            ("copilot", ACCENT),
            ("aider", RED),
            ("cursor", ACCENT),
            ("opencode", TEXT),
        ],
        other_tool: TEXT,
        tool_chip: Some(PURPLE),
        group_chip: CYAN,
        popup_border: [fg(PURPLE), fg(GREEN), fg(YELLOW), fg(RED)],
        popup_title: [bold(PURPLE), bold(GREEN), bold(YELLOW), bold(RED)],
        // the screen behind a popup darker and in the dim colour, the
        // popup on the lighter surface
        backdrop: Style::new().fg(DIM).bg(SURFACE_DARK),
        input: Style::new().fg(TEXT).bg(SURFACE_DARK),
        input_focused: Style::new().fg(TEXT).bg(SELECTION),
        placeholder: Style::new()
            .fg(TEXT_SECONDARY)
            .add_modifier(Modifier::ITALIC),
        field_label: fg(TEXT_SECONDARY),
        field_label_focused: bold(ACCENT),
        popup_heading: bold(BG).bg(CYAN),
        prompt: bold(BG).bg(ACCENT),
        prompt_warn: bold(BG).bg(YELLOW),
    }
};

thread_local! {
    /// The palette of the frame being drawn on this thread.
    static CURRENT: Cell<&'static Palette> = const { Cell::new(&TERMINAL) };
}

/// Draw with `theme` until the returned guard is dropped (a frame).
/// Outside a frame the style functions use the terminal palette.
pub fn apply(theme: Theme) -> Applied {
    Applied(CURRENT.replace(theme.palette()))
}

/// Restores the previous palette when dropped.
#[must_use]
pub struct Applied(&'static Palette);

impl Drop for Applied {
    fn drop(&mut self) {
        CURRENT.set(self.0);
    }
}

/// The palette in use.
pub fn palette() -> &'static Palette {
    CURRENT.get()
}

/// Every foreground colour the terminal theme may use (see the module
/// docs).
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

/// The glyph of a status, as agent-deck draws it, but for waiting: `◉`,
/// not agent-deck's half-filled circle (U+25D0), which common terminal
/// fonts lack (drawn from a fallback font, it spills into the next cell).
pub fn glyph(s: Status) -> &'static str {
    match s {
        Status::Starting => "⟳",
        Status::Running => "●",
        Status::Waiting => "◉",
        Status::Idle => "○",
        Status::Stopped => "■",
        Status::Error => "✕",
    }
}

pub fn status_color(s: Status) -> Color {
    palette().status[status_index(s)]
}

/// The selection marker in the left gutter of the keybinding and
/// notification screens, as agent-deck draws it (the session list has no
/// marker: its selection bar alone shows the selection).
pub const MARKER: &str = "▶";

/// The palette role a dot of the header logo is drawn in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogoRole {
    /// A status glyph's colour.
    Status(Status),
    /// The logo's own colour ([`Palette::logo`]).
    Logo,
}

/// The header logo's dots, left to right, each a glyph and its palette
/// role: "● ● ○" in green (running's colour), orange (the logo's own; the
/// waiting glyph stays `◉` in yellow) and grey (idle's colour), drawn a
/// cell apart (a glyph drawn from a fallback font can be wider than its
/// cell, and it would run into the next dot).
pub const LOGO: [(&str, LogoRole); 3] = [
    ("●", LogoRole::Status(Status::Running)),
    ("●", LogoRole::Logo),
    ("○", LogoRole::Status(Status::Idle)),
];

/// A dot of the header logo ([`LOGO`]) in its role's colour, plain: a fixed
/// brand mark, whatever the sessions' statuses (the counts next to it tell
/// which are present).
pub fn logo(role: LogoRole) -> Style {
    match role {
        LogoRole::Status(s) => status_glyph(s),
        LogoRole::Logo => Style::new().fg(palette().logo),
    }
}

/// Statuses that need the user: their glyphs in the list and their words
/// are drawn bold.
pub fn needs_attention(s: Status) -> bool {
    matches!(s, Status::Waiting | Status::Error)
}

/// `style`, bold when `s` needs the user.
fn emphasis(s: Status, style: Style) -> Style {
    if needs_attention(s) {
        style.add_modifier(Modifier::BOLD)
    } else {
        style
    }
}

/// Glyph and status word.
pub fn status_style(s: Status) -> Style {
    emphasis(s, Style::new().fg(status_color(s)))
}

/// A status glyph in its colour, never bold (where the words next to it
/// carry the weight: the preview's title and Status row).
pub fn status_glyph(s: Status) -> Style {
    Style::new().fg(status_color(s))
}

/// A status counted, glyph and count ("● 2", "◉ 2"): the header's counts,
/// the filter chips', a group's, as agent-deck draws them (in a colour that
/// also reads as text, never bold).
pub fn status_count(s: Status) -> Style {
    Style::new().fg(palette().status_count[status_index(s)])
}

/// A status named in words ("2 running"). The default colour in the
/// terminal theme (coloured words are hard to read on light themes).
pub fn status_label(s: Status) -> Style {
    palette().status_label[status_index(s)]
}

/// [`status_label`], bold when the status wants the user.
pub fn status_word(s: Status) -> Style {
    emphasis(s, status_label(s))
}

/// A status named after a title (the preview's "○ idle"): the quiet
/// statuses dim, never bold (the title is the line's emphasis).
pub fn status_badge(s: Status) -> Style {
    palette().status_badge[status_index(s)]
}

/// A session's title in the list, as agent-deck draws it: the text colour,
/// bold while it works or waits, underlined after an error (told apart
/// without colour; the selection bar keeps the bold only).
pub fn session_title(s: Status) -> Style {
    match s {
        Status::Running | Status::Waiting => text().add_modifier(Modifier::BOLD),
        Status::Error => text().add_modifier(Modifier::UNDERLINED),
        Status::Starting | Status::Idle | Status::Stopped => text(),
    }
}

/// The whole frame, before anything is drawn on it (agent-deck paints its
/// own background; the terminal theme leaves the terminal's).
pub fn base() -> Style {
    palette().base
}

/// The whole area of a popup.
pub fn popup() -> Style {
    palette().surface
}

/// The frame of a popup.
pub fn popup_border(kind: Popup) -> Style {
    palette().popup_border[kind as usize]
}

/// The title in a popup's frame.
pub fn popup_title(kind: Popup) -> Style {
    palette().popup_title[kind as usize]
}

/// What is behind an open popup (replaces the cells' styles).
pub fn backdrop() -> Style {
    palette().backdrop
}

/// A dialog's editable field, across its width.
pub fn input(focused: bool) -> Style {
    let p = palette();
    if focused { p.input_focused } else { p.input }
}

/// The placeholder of an empty field (patched onto the field).
pub fn placeholder() -> Style {
    palette().placeholder
}

/// A dialog field's label (the focused one also marks its row).
pub fn field_label(focused: bool) -> Style {
    let p = palette();
    if focused {
        p.field_label_focused
    } else {
        p.field_label
    }
}

/// A section heading in a popup.
pub fn popup_heading() -> Style {
    palette().popup_heading
}

/// The keybinding screen's prompt line: waiting for a key, or (`warn`)
/// asking a question.
pub fn prompt(warn: bool) -> Style {
    let p = palette();
    if warn { p.prompt_warn } else { p.prompt }
}

/// Plain text.
pub fn text() -> Style {
    palette().text
}

/// Chrome only: rules, separators, the divider. `DarkGray` in the
/// terminal theme is very faint in some themes, so text never uses it.
pub fn muted() -> Style {
    palette().muted
}

/// The tree guides of the list (decoration, never the glyph's colour).
pub fn guide() -> Style {
    palette().guide
}

/// What is there but empty: zero counts on the filter chips, "not
/// running".
pub fn faint() -> Style {
    palette().faint
}

/// Secondary text (status details, timings, placeholders): in the terminal
/// theme the default colour, faint. Faint scales with the theme's own
/// contrast, so it stays readable where `DarkGray` would not; never the
/// only carrier of something essential.
pub fn secondary() -> Style {
    palette().secondary
}

/// A hint or a stand-in for a value ("none yet", "capturing…", what a
/// start would do): [`secondary`] and slanted, as agent-deck writes its
/// hints in italics.
pub fn hint() -> Style {
    secondary().add_modifier(Modifier::ITALIC)
}

/// Section titles, the app name, the preview's title.
pub fn heading() -> Style {
    palette().heading
}

/// Group names; the keybinding screen's sections.
pub fn section() -> Style {
    palette().section
}

/// A group's `▾`/`▸`.
pub fn expander() -> Style {
    palette().expander
}

/// The group the TUI is limited to (`-g`), in the header.
pub fn scope() -> Style {
    palette().scope
}

/// A key named inside a sentence ("Press n to create one.").
pub fn key() -> Style {
    palette().key
}

/// A key cap in the footer and in action lists.
pub fn key_chip() -> Style {
    palette().key_chip
}

/// A key cap on the selection bar (keybinding screen).
pub fn key_chip_in_bar() -> Style {
    palette().key_chip_in_bar
}

/// A label chip in colour `c`: filled with `c` (in the terminal theme by
/// reverse video: the text takes the terminal background, so it reads in
/// any theme).
pub fn chip(c: Color) -> Style {
    match palette().chip_text {
        None => Style::new().fg(c).add_modifier(Modifier::REVERSED),
        Some(t) => Style::new().fg(t).bg(c),
    }
}

/// The active status filter chip (`None`: "All"). In the terminal theme
/// reverse video in the default colours, the strongest contrast in any
/// theme.
pub fn active_chip(st: Option<Status>) -> Style {
    let p = palette();
    let c = st.map_or(p.chip_all, |s| p.chip_status[status_index(s)]);
    chip(c).add_modifier(Modifier::BOLD)
}

/// `style` on a filter chip that has sessions (filled in agent-deck).
pub fn filter_chip(style: Style) -> Style {
    style.patch(palette().chip_fill)
}

/// The preview's chip for a tool.
pub fn tool_chip(tool: &str) -> Style {
    chip(palette().tool_chip.unwrap_or_else(|| tool_color(tool)))
}

/// The preview's chip for a group.
pub fn group_chip() -> Style {
    chip(palette().group_chip)
}

/// Colour of a tool name: Claude and shells are told apart at a glance.
pub fn tool_color(tool: &str) -> Color {
    let p = palette();
    p.tools
        .iter()
        .find(|(name, _)| *name == tool)
        .map_or(p.other_tool, |(_, c)| *c)
}

/// A tool name.
pub fn tool(tool: &str) -> Style {
    Style::new().fg(tool_color(tool))
}

pub fn error() -> Style {
    palette().error
}

/// An error message inside a dialog or the preview.
pub fn error_text() -> Style {
    palette().error_text
}

pub fn warn() -> Style {
    palette().warn
}

pub fn ok() -> Style {
    palette().ok
}

/// An action in progress ("stopping…").
pub fn busy() -> Style {
    palette().busy
}

/// The selection marker in a screen's left gutter ([`MARKER`]).
pub fn marker() -> Style {
    palette().marker
}

/// `style` inside the selection bar: the bar's colours (reverse video in
/// the default colours in the terminal theme: maximum contrast in every
/// theme); bold and italic survive.
pub fn in_bar(style: Style) -> Style {
    let keep = style.add_modifier & (Modifier::BOLD | Modifier::ITALIC);
    palette().bar.add_modifier(keep)
}

/// WCAG 2 contrast ratio of two RGB colours (1 to 21); `None` unless both
/// are RGB.
#[cfg(test)]
pub(crate) fn contrast(a: Color, b: Color) -> Option<f64> {
    fn luminance(c: Color) -> Option<f64> {
        let Color::Rgb(r, g, b) = c else {
            return None;
        };
        let lin = |v: u8| {
            let v = f64::from(v) / 255.0;
            if v <= 0.04045 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        Some(0.2126 * lin(r) + 0.7152 * lin(g) + 0.0722 * lin(b))
    }
    let (la, lb) = (luminance(a)?, luminance(b)?);
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    Some((hi + 0.05) / (lo + 0.05))
}

/// Every colour a palette names (tests).
#[cfg(test)]
pub(crate) fn colours(p: &Palette) -> Vec<Color> {
    let Palette {
        rgb: _,
        base,
        surface,
        text,
        secondary,
        muted,
        guide,
        faint,
        heading,
        section,
        expander,
        scope,
        key,
        key_chip,
        key_chip_in_bar,
        marker,
        bar,
        chip_text,
        chip_fill,
        chip_all,
        chip_status,
        status,
        status_count,
        status_label,
        status_badge,
        logo,
        error,
        error_text,
        warn,
        ok,
        busy,
        tools,
        other_tool,
        tool_chip,
        group_chip,
        popup_border,
        popup_title,
        backdrop,
        input,
        input_focused,
        placeholder,
        field_label,
        field_label_focused,
        popup_heading,
        prompt,
        prompt_warn,
    } = p;
    let mut styles = vec![
        *base,
        *surface,
        *text,
        *secondary,
        *muted,
        *guide,
        *faint,
        *heading,
        *section,
        *expander,
        *scope,
        *key,
        *key_chip,
        *key_chip_in_bar,
        *marker,
        *bar,
        *chip_fill,
        *error,
        *error_text,
        *warn,
        *ok,
        *busy,
        *backdrop,
        *input,
        *input_focused,
        *placeholder,
        *field_label,
        *field_label_focused,
        *popup_heading,
        *prompt,
        *prompt_warn,
    ];
    styles.extend(status_label);
    styles.extend(status_badge);
    styles.extend(popup_border);
    styles.extend(popup_title);
    let mut out: Vec<Color> = styles
        .iter()
        .flat_map(|s| [s.fg, s.bg, s.underline_color])
        .flatten()
        .collect();
    out.extend(chip_text.iter().chain(tool_chip));
    out.extend(chip_status.iter().chain(status).chain(status_count));
    out.extend([*chip_all, *logo, *other_tool, *group_chip]);
    out.extend(tools.iter().map(|(_, c)| *c));
    out.sort_by_key(|c| format!("{c:?}"));
    out.dedup();
    out
}

#[cfg(test)]
mod tests;
