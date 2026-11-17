//! Theme tests: choosing a theme, the terminal theme as it always was, the
//! agent-deck palette's contrast.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use super::tokyo_night::*;
use super::*;

const STATUSES: [Status; 6] = [
    Status::Starting,
    Status::Running,
    Status::Waiting,
    Status::Idle,
    Status::Stopped,
    Status::Error,
];

#[test]
fn the_configured_theme_is_used_where_the_terminal_allows_it() {
    let tc = Some("truecolor");
    // the default, in a 24-bit terminal
    let c = choose(&crate::core::config::Config::default().tui.theme, false, tc);
    assert_eq!(c.theme, Theme::AgentDeck);
    assert_eq!(Theme::default(), Theme::AgentDeck);
    assert_eq!((c.fallback, c.problem.clone()), (None, None));
    assert_eq!(
        c.summary(),
        "agent-deck: Tokyo Night in 24-bit colour, on its own background"
    );
    // asked for by name
    for t in Theme::ALL {
        assert_eq!(Theme::from_name(t.name()), Some(t));
        let c = choose(t.name(), false, tc);
        assert_eq!((c.theme, c.wanted, c.fallback), (t, t, None));
        assert!(c.problem.is_none());
    }
    // `24bit` and any case also advertise 24-bit colour
    for v in ["truecolor", "24bit", "TrueColor", "24BIT"] {
        assert_eq!(choose("agent-deck", false, Some(v)).theme, Theme::AgentDeck);
    }
}

#[test]
fn a_name_that_is_no_theme_is_a_problem_and_the_default_applies() {
    for bad in ["neon", "", "Agent-Deck", "agent_deck", " terminal"] {
        let c = choose(bad, false, Some("truecolor"));
        assert_eq!(c.theme, Theme::AgentDeck, "{bad:?}");
        assert_eq!(c.wanted, Theme::AgentDeck);
        let p = c.problem.unwrap();
        assert_eq!(
            p,
            format!(
                "[tui] theme: unknown theme '{bad}' (expected agent-deck or terminal); \
                 using 'agent-deck'"
            )
        );
    }
    // and the default still falls back where it cannot be drawn
    let c = choose("neon", false, None);
    assert_eq!(c.theme, Theme::Terminal);
    assert!(c.problem.is_some() && c.fallback.is_some());
}

#[test]
fn no_color_and_terminals_without_24_bit_colour_get_the_terminal_theme() {
    let c = choose("agent-deck", true, Some("truecolor"));
    assert_eq!((c.theme, c.wanted), (Theme::Terminal, Theme::AgentDeck));
    assert_eq!(c.fallback, Some("NO_COLOR is set"));
    assert_eq!(
        c.summary(),
        "terminal instead of agent-deck: NO_COLOR is set"
    );
    for colorterm in [None, Some(""), Some("256color"), Some("yes"), Some("1")] {
        let c = choose("agent-deck", false, colorterm);
        assert_eq!(c.theme, Theme::Terminal, "{colorterm:?}");
        assert!(
            c.fallback
                .unwrap()
                .contains("COLORTERM is not truecolor or 24bit"),
            "{colorterm:?}"
        );
        assert!(c.problem.is_none());
    }
    // the terminal theme needs nothing: never a fallback
    for (no_color, colorterm) in [(true, None), (false, None), (true, Some("truecolor"))] {
        let c = choose("terminal", no_color, colorterm);
        assert_eq!((c.theme, c.fallback), (Theme::Terminal, None));
        assert_eq!(
            c.summary(),
            "terminal: the terminal's own palette and background"
        );
    }
}

#[test]
fn a_palette_is_in_use_for_a_frame_only() {
    assert_eq!(palette(), &TERMINAL, "outside a frame");
    {
        let _a = apply(Theme::AgentDeck);
        assert_eq!(palette(), &AGENT_DECK);
        assert_eq!(text(), Style::new().fg(TEXT));
        {
            let _b = apply(Theme::Terminal);
            assert_eq!(text(), Style::new());
        }
        assert_eq!(palette(), &AGENT_DECK, "restored");
    }
    assert_eq!(palette(), &TERMINAL);
    assert!(AGENT_DECK.rgb && !TERMINAL.rgb);
}

/// The terminal theme gives every style exactly what it was before themes
/// existed (the definitions are repeated here as they were).
#[test]
fn the_terminal_theme_is_what_the_tui_always_drew() {
    let _t = apply(Theme::Terminal);
    let blue_bold = Style::new().fg(Color::Blue).add_modifier(Modifier::BOLD);
    let old_status_color = |s: Status| match s {
        Status::Starting => Color::Cyan,
        Status::Running => Color::Green,
        Status::Waiting => Color::Yellow,
        Status::Idle => Color::Reset,
        Status::Stopped => Color::DarkGray,
        Status::Error => Color::Red,
    };
    for s in STATUSES {
        let bold = matches!(s, Status::Waiting | Status::Error);
        assert_eq!(status_color(s), old_status_color(s));
        let st = Style::new().fg(old_status_color(s));
        assert_eq!(
            status_style(s),
            if bold {
                st.add_modifier(Modifier::BOLD)
            } else {
                st
            }
        );
        // a counted status ("● 2", agent-deck's): the status colour, never
        // bold (changed deliberately: the counts were bold for waiting and
        // error); so is a glyph next to words that carry the weight
        assert_eq!(status_count(s), st);
        assert_eq!(status_glyph(s), st);
        // words about a status: the default colour, bold when it wants the user
        assert_eq!(status_label(s), Style::new());
        assert_eq!(
            status_word(s),
            if bold {
                Style::new().add_modifier(Modifier::BOLD)
            } else {
                Style::new()
            }
        );
        // after a title: the default colour, the quiet statuses faint
        let quiet = matches!(s, Status::Idle | Status::Stopped);
        assert_eq!(
            status_badge(s),
            if quiet {
                Style::new().add_modifier(Modifier::DIM)
            } else {
                Style::new()
            }
        );
        // a title in the list: bold while it works or waits, underlined
        // after an error (changed deliberately, as agent-deck: the titles
        // were bold for waiting and error)
        let title = match s {
            Status::Running | Status::Waiting => Modifier::BOLD,
            Status::Error => Modifier::UNDERLINED,
            Status::Starting | Status::Idle | Status::Stopped => Modifier::empty(),
        };
        assert_eq!(session_title(s), Style::new().add_modifier(title));
    }
    assert_eq!(text(), Style::new());
    assert_eq!(base(), Style::new());
    assert_eq!(popup(), Style::new());
    assert_eq!(muted(), Style::new().fg(Color::DarkGray));
    // the guides, the zero chips and "not running" were drawn DarkGray
    assert_eq!(guide(), muted());
    assert_eq!(faint(), muted());
    assert_eq!(faint(), status_style(Status::Stopped));
    assert_eq!(secondary(), Style::new().add_modifier(Modifier::DIM));
    // hints: faint and slanted (added with agent-deck's italic hints)
    assert_eq!(
        hint(),
        Style::new().add_modifier(Modifier::DIM | Modifier::ITALIC)
    );
    for s in [heading(), section(), expander(), key(), marker()] {
        assert_eq!(s, blue_bold);
    }
    assert_eq!(scope(), Style::new().fg(Color::Cyan));
    let chip_key = Style::new()
        .fg(Color::Blue)
        .add_modifier(Modifier::REVERSED | Modifier::BOLD);
    assert_eq!(key_chip(), chip_key);
    assert_eq!(key_chip_in_bar(), chip_key);
    for c in ALLOWED_FG {
        assert_eq!(chip(c), Style::new().fg(c).add_modifier(Modifier::REVERSED));
    }
    let active = Style::new()
        .fg(Color::Reset)
        .add_modifier(Modifier::REVERSED | Modifier::BOLD);
    assert_eq!(active_chip(None), active);
    for s in STATUSES {
        assert_eq!(active_chip(Some(s)), active);
        assert_eq!(filter_chip(status_style(s)), status_style(s));
    }
    for (t, c) in [
        ("claude", Color::Magenta),
        ("shell", Color::Cyan),
        ("aider", Color::Blue),
        ("gemini", Color::Blue),
        ("", Color::Blue),
    ] {
        assert_eq!(tool_color(t), c);
        assert_eq!(tool(t), Style::new().fg(c));
        assert_eq!(tool_chip(t), chip(c));
    }
    assert_eq!(group_chip(), chip(Color::Cyan));
    assert_eq!(
        error(),
        Style::new().fg(Color::Red).add_modifier(Modifier::BOLD)
    );
    assert_eq!(error_text(), Style::new().fg(Color::Red));
    assert_eq!(
        warn(),
        Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD)
    );
    assert_eq!(ok(), Style::new().fg(Color::Green));
    assert_eq!(busy(), Style::new().fg(Color::Magenta));
    for (kind, c) in [
        (Popup::Plain, Color::Blue),
        (Popup::Create, Color::Green),
        (Popup::Confirm, Color::Yellow),
        (Popup::Danger, Color::Red),
    ] {
        assert_eq!(popup_border(kind), Style::new().fg(c));
        assert_eq!(popup_title(kind), Style::new().add_modifier(Modifier::BOLD));
    }
    for m in [
        Modifier::empty(),
        Modifier::BOLD,
        Modifier::ITALIC,
        Modifier::BOLD | Modifier::ITALIC | Modifier::UNDERLINED,
    ] {
        let s = Style::new().fg(Color::Green).add_modifier(m);
        let keep = m & (Modifier::BOLD | Modifier::ITALIC);
        assert_eq!(
            in_bar(s),
            Style::new().add_modifier(keep | Modifier::REVERSED)
        );
    }
    // popups: added with the dimmed backdrop and the filled fields (ANSI
    // has no fills: dim behind a popup, underlined fields, the focused one
    // and the prompts in reverse video)
    assert_eq!(backdrop(), Style::new().add_modifier(Modifier::DIM));
    assert_eq!(
        input(false),
        Style::new().add_modifier(Modifier::UNDERLINED)
    );
    assert_eq!(input(true), Style::new().add_modifier(Modifier::REVERSED));
    assert_eq!(
        placeholder(),
        Style::new().add_modifier(Modifier::DIM | Modifier::ITALIC)
    );
    assert_eq!(field_label(false), Style::new());
    assert_eq!(field_label(true), blue_bold);
    assert_eq!(
        popup_heading(),
        blue_bold.add_modifier(Modifier::UNDERLINED)
    );
    assert_eq!(prompt(false), blue_bold.add_modifier(Modifier::REVERSED));
    assert_eq!(
        prompt(true),
        Style::new()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD | Modifier::REVERSED)
    );
    // only the colours that read on dark and light backgrounds
    for c in colours(&TERMINAL) {
        assert!(ALLOWED_FG.contains(&c), "{c:?}");
    }
}

#[test]
fn contrast_is_the_wcag_ratio() {
    let (black, white) = (Color::from_u32(0), Color::from_u32(0xffffff));
    assert!((contrast(black, white).unwrap() - 21.0).abs() < 1e-9);
    assert!((contrast(white, black).unwrap() - 21.0).abs() < 1e-9);
    assert!((contrast(TEXT, TEXT).unwrap() - 1.0).abs() < 1e-9);
    // a known pair: #777777 on white is 4.48
    let grey = Color::from_u32(0x777777);
    assert!((contrast(grey, white).unwrap() - 4.48).abs() < 0.01);
    assert_eq!(contrast(Color::Reset, white), None);
}

/// Text in the agent-deck theme is readable on what it is drawn on (WCAG
/// AA: 4.5), the status glyphs as graphics (3); only decoration (rules,
/// separators: BORDER) is dimmer.
#[test]
fn agent_deck_text_has_enough_contrast() {
    let _t = apply(Theme::AgentDeck);
    let p = palette();
    let check = |what: &str, fg: Color, bg: Color, min: f64| {
        let r = contrast(fg, bg).unwrap_or_else(|| panic!("{what}: not RGB"));
        assert!(r >= min, "{what}: {fg:?} on {bg:?} is {r:.2} < {min}");
    };
    let fg_of = |s: Style| s.fg.unwrap();
    // text on the frame and in popups
    let mut on_any: Vec<(String, Color)> = vec![
        ("text".into(), fg_of(text())),
        ("secondary".into(), fg_of(secondary())),
        ("hint".into(), fg_of(hint())),
        ("faint".into(), fg_of(faint())),
        ("heading".into(), fg_of(heading())),
        ("section".into(), fg_of(section())),
        ("scope".into(), fg_of(scope())),
        ("key".into(), fg_of(key())),
        ("marker".into(), fg_of(marker())),
        ("error".into(), fg_of(error())),
        ("error text".into(), fg_of(error_text())),
        ("warn".into(), fg_of(warn())),
        ("ok".into(), fg_of(ok())),
        ("busy".into(), fg_of(busy())),
        ("other tool".into(), p.other_tool),
    ];
    on_any.extend(p.tools.iter().map(|(t, c)| (format!("tool {t}"), *c)));
    for s in STATUSES {
        on_any.push((format!("{s} label"), fg_of(status_label(s))));
        on_any.push((format!("{s} count"), fg_of(status_count(s))));
        on_any.push((format!("{s} badge"), fg_of(status_badge(s))));
        on_any.push((format!("{s} title"), fg_of(session_title(s))));
    }
    for kind in [Popup::Plain, Popup::Create, Popup::Confirm, Popup::Danger] {
        on_any.push((format!("{kind:?} title"), fg_of(popup_title(kind))));
    }
    for (what, c) in &on_any {
        check(what, *c, BG, 4.5);
        check(what, *c, SURFACE, 4.5);
    }
    assert_eq!(base().bg, Some(BG));
    assert_eq!(popup().bg, Some(SURFACE));
    // the selection bar, key chips (also on the bar), filled chips
    let bar = in_bar(text());
    check("selection bar", bar.fg.unwrap(), bar.bg.unwrap(), 4.5);
    for (what, s) in [
        ("key chip", key_chip()),
        ("key chip in bar", key_chip_in_bar()),
    ] {
        check(what, s.fg.unwrap(), s.bg.unwrap(), 4.5);
    }
    let mut chips = vec![
        ("All".to_string(), active_chip(None)),
        ("tool".to_string(), tool_chip("claude")),
        ("group".to_string(), group_chip()),
    ];
    for s in STATUSES {
        chips.push((format!("{s} filter"), active_chip(Some(s))));
    }
    for (what, s) in chips {
        assert!(!s.add_modifier.contains(Modifier::REVERSED), "{what}");
        check(&what, s.fg.unwrap(), s.bg.unwrap(), 4.5);
    }
    // the filter chips that have sessions: text and glyphs on the fill
    let fill = filter_chip(text()).bg.unwrap();
    check("filter chip", fg_of(text()), fill, 4.5);
    // (their counts in the status colour)
    for s in STATUSES {
        check(
            &format!("{s} chip count"),
            fg_of(status_count(s)),
            fill,
            4.5,
        );
    }
    // the key chip on the bar is told apart from the bar
    assert_ne!(key_chip_in_bar().bg, bar.bg);
    // popups: the fields' text and placeholders on their fills, labels on
    // the surface, the headings and prompts filled
    for focused in [false, true] {
        let fill = input(focused).bg.unwrap();
        assert_ne!(Some(fill), popup().bg, "a field stands out from the popup");
        check("field text", fg_of(input(focused)), fill, 4.5);
        check("placeholder", fg_of(placeholder()), fill, 4.5);
        check("field label", fg_of(field_label(focused)), SURFACE, 4.5);
        check("choice arrows", fg_of(key()), fill, 3.0);
    }
    assert_ne!(input(true).bg, input(false).bg);
    assert_ne!(field_label(true), field_label(false));
    for (what, s) in [
        ("popup heading", popup_heading()),
        ("prompt", prompt(false)),
        ("prompt warn", prompt(true)),
    ] {
        check(what, s.fg.unwrap(), s.bg.unwrap(), 4.5);
    }
    // the backdrop is inactive (WCAG exempts it): dimmed, still legible,
    // darker than the frame so the popup stands out
    let b = backdrop();
    check("backdrop", b.fg.unwrap(), b.bg.unwrap(), 3.0);
    assert!(contrast(b.fg.unwrap(), b.bg.unwrap()) < contrast(TEXT, BG));
    assert!(b.add_modifier.is_empty());
    assert!(contrast(SURFACE, b.bg.unwrap()) > contrast(SURFACE, BG));
    // status glyphs are graphics: 3 on the frame, popups and filter chips
    for s in STATUSES {
        for bg in [BG, SURFACE, fill] {
            check(&format!("{s} glyph"), status_color(s), bg, 3.0);
        }
    }
    // every colour of the palette is Tokyo Night, in RGB
    let tokyo = [
        BG,
        SURFACE,
        SURFACE_DARK,
        SELECTION,
        BORDER,
        TEXT,
        TEXT_SECONDARY,
        DIM,
        ACCENT,
        PURPLE,
        CYAN,
        GREEN,
        YELLOW,
        ORANGE,
        RED,
    ];
    for c in colours(&AGENT_DECK) {
        assert!(tokyo.contains(&c), "{c:?}");
    }
}

/// agent-deck's glyphs (but for waiting's `◉`, see [`glyph`]): one per
/// status, the selection marker, the logo's dots. Each is one cell, measured as the TUI measures every glyph
/// (`unicode-width`), and laid out so by ratatui.
#[test]
fn glyphs_are_agent_decks_and_one_cell_wide() {
    use ratatui::buffer::CellWidth;
    use ratatui::text::Span;
    let table = [
        (Status::Starting, "⟳"),
        (Status::Running, "●"),
        (Status::Waiting, "◉"),
        (Status::Idle, "○"),
        (Status::Stopped, "■"),
        (Status::Error, "✕"),
    ];
    for (s, g) in table {
        assert_eq!(glyph(s), g, "{s}");
    }
    let mut distinct: Vec<&str> = STATUSES.iter().map(|s| glyph(*s)).collect();
    distinct.sort_unstable();
    distinct.dedup();
    assert_eq!(distinct.len(), STATUSES.len(), "one glyph per status");
    assert_eq!(MARKER, "▶");
    let logo = LOGO.map(|(g, _)| g);
    assert_eq!(logo.join(" "), "● ● ○");
    for g in STATUSES
        .iter()
        .map(|s| glyph(*s))
        .chain([MARKER])
        .chain(logo)
    {
        assert_eq!(crate::tui::text::width(g), 1, "{g}");
        assert_eq!(crate::core::text::width(g), 1, "{g} in a terminal");
        let laid: usize = Span::raw(g)
            .styled_graphemes(Style::default())
            .map(|c| usize::from(c.symbol.cell_width()))
            .sum();
        assert_eq!(laid, 1, "{g} in ratatui's buffer");
    }
}

/// The header logo is a fixed brand mark, "● ● ○": green (the running
/// glyph's colour), orange (the logo's own role, not the waiting glyph's
/// nor Claude's) and grey (the idle glyph's colour), plain (no bold, no
/// dim), in both themes; the terminal theme, which has no orange, in its
/// ANSI green, yellow and default colour. The waiting glyph stays `◉` in
/// yellow.
#[test]
fn the_logo_dots_are_green_orange_and_grey() {
    assert_eq!(
        LOGO,
        [
            ("●", LogoRole::Status(Status::Running)),
            ("●", LogoRole::Logo),
            ("○", LogoRole::Status(Status::Idle)),
        ]
    );
    for (theme, want) in [
        (Theme::AgentDeck, [GREEN, ORANGE, DIM]),
        (Theme::Terminal, [Color::Green, Color::Yellow, Color::Reset]),
    ] {
        let _t = apply(theme);
        let at = theme.name();
        for ((g, role), c) in LOGO.into_iter().zip(want) {
            assert_eq!(logo(role), Style::new().fg(c), "{at} {g} {role:?}");
            if let LogoRole::Status(s) = role {
                assert_eq!(logo(role).fg, Some(status_color(s)), "{at} {s}");
            }
        }
        assert_eq!(palette().logo, want[1], "{at}");
        // three different colours: the mark reads as a logo, not a smudge
        let mut colours: Vec<String> = LOGO
            .iter()
            .map(|(_, r)| format!("{:?}", logo(*r).fg))
            .collect();
        colours.sort_unstable();
        colours.dedup();
        assert_eq!(colours.len(), LOGO.len(), "{at}");
        // the waiting status keeps its glyph and colour
        assert_eq!(glyph(Status::Waiting), "◉", "{at}");
        let yellow = if theme == Theme::AgentDeck {
            YELLOW
        } else {
            Color::Yellow
        };
        assert_eq!(status_color(Status::Waiting), yellow, "{at}");
    }
    // agent-deck: the orange is Tokyo Night's (Claude's too), a role of its own
    let _t = apply(Theme::AgentDeck);
    assert_eq!(tool_color("claude"), ORANGE);
    assert_ne!(logo(LogoRole::Logo).fg, Some(status_color(Status::Waiting)));
    // the dots are graphics: they read on the frame (3, as status glyphs)
    for (g, role) in LOGO {
        let ratio = contrast(logo(role).fg.unwrap(), BG).unwrap();
        assert!(ratio >= 3.0, "{g} {role:?} {ratio:.2}");
    }
}

/// agent-deck's roles: the colours it gives the same things.
#[test]
fn agent_deck_roles_are_agent_decks() {
    let _t = apply(Theme::AgentDeck);
    assert_eq!(status_color(Status::Running), GREEN);
    assert_eq!(status_color(Status::Waiting), YELLOW);
    assert_eq!(status_color(Status::Starting), YELLOW);
    assert_eq!(status_color(Status::Idle), DIM);
    assert_eq!(status_color(Status::Stopped), DIM);
    assert_eq!(status_color(Status::Error), RED);
    // a counted status in one colour ("● 2 running", "○ 24"): idle in the
    // text colour, stopped in agent-deck's dim (the secondary text colour
    // here, for contrast); never bold
    for (s, c) in STATUSES
        .into_iter()
        .zip([YELLOW, GREEN, YELLOW, TEXT, TEXT_SECONDARY, RED])
    {
        assert_eq!(status_count(s), Style::new().fg(c), "{s}");
        assert_eq!(status_label(s), Style::new().fg(c), "{s}");
    }
    // after the preview's title: idle and stopped dim
    for (s, c) in
        STATUSES
            .into_iter()
            .zip([YELLOW, GREEN, YELLOW, TEXT_SECONDARY, TEXT_SECONDARY, RED])
    {
        assert_eq!(status_badge(s), Style::new().fg(c), "{s}");
    }
    // titles: the text colour, bold while working or waiting, underlined
    // after an error
    let title = Style::new().fg(TEXT);
    assert_eq!(session_title(Status::Idle), title);
    assert_eq!(session_title(Status::Stopped), title);
    assert_eq!(session_title(Status::Starting), title);
    assert_eq!(
        session_title(Status::Running),
        title.add_modifier(Modifier::BOLD)
    );
    assert_eq!(
        session_title(Status::Waiting),
        title.add_modifier(Modifier::BOLD)
    );
    assert_eq!(
        session_title(Status::Error),
        title.add_modifier(Modifier::UNDERLINED)
    );
    // hints in italics, in the secondary colour (agent-deck's dim, for
    // contrast)
    assert_eq!(
        hint(),
        Style::new()
            .fg(TEXT_SECONDARY)
            .add_modifier(Modifier::ITALIC)
    );
    assert_eq!(
        heading(),
        Style::new().fg(ACCENT).add_modifier(Modifier::BOLD)
    );
    assert_eq!(
        section(),
        Style::new().fg(CYAN).add_modifier(Modifier::BOLD)
    );
    assert_eq!(muted().fg, Some(BORDER));
    assert_eq!(guide().fg, Some(TEXT));
    assert_eq!(in_bar(text()), Style::new().fg(BG).bg(ACCENT));
    assert_eq!(
        in_bar(text().add_modifier(Modifier::BOLD | Modifier::UNDERLINED)),
        Style::new().fg(BG).bg(ACCENT).add_modifier(Modifier::BOLD)
    );
    assert_eq!((key_chip().fg, key_chip().bg), (Some(BG), Some(ACCENT)));
    assert_eq!(tool_color("claude"), ORANGE);
    assert_eq!(tool_color("shell"), TEXT);
    assert_eq!(tool_color("aider"), RED);
    assert_eq!(tool_color("my-tool"), TEXT);
    assert_eq!(tool_chip("shell").bg, Some(PURPLE));
    assert_eq!(group_chip().bg, Some(CYAN));
    assert_eq!(active_chip(None).bg, Some(ACCENT));
    assert_eq!(active_chip(Some(Status::Running)).bg, Some(GREEN));
    assert_eq!(active_chip(Some(Status::Error)).bg, Some(RED));
    assert_eq!(popup_border(Popup::Plain).fg, Some(PURPLE));
    assert_eq!(popup_border(Popup::Danger).fg, Some(RED));
    assert_eq!(popup_border(Popup::Confirm).fg, Some(YELLOW));
}
