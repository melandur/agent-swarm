//! Minimal ANSI SGR parser for `tmux capture-pane -e` output.
//!
//! Turns text with SGR escape sequences (colours, bold, ...) into ratatui
//! [`Line`]s. Other escape sequences (non-SGR CSI, OSC such as hyperlinks,
//! DCS/APC/PM/SOS strings, charset designations such as `ESC ( B`) are
//! dropped whole, control characters too; tabs are expanded. Styles carry
//! across lines, which is how tmux emits them (each line's sequences are
//! relative to the end of the previous line).

use std::iter::Peekable;
use std::str::Chars;

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

/// Longest line kept (in characters); the rest is cut. Capture lines can be
/// arbitrarily long when tmux joins wrapped lines.
const MAX_LINE_CHARS: usize = 1024;

/// Parse captured pane text into styled lines.
pub fn parse(text: &str) -> Vec<Line<'static>> {
    let mut style = Style::default();
    text.split('\n')
        .map(|l| parse_line(l, &mut style))
        .collect()
}

fn parse_line(line: &str, style: &mut Style) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut buf = String::new();
    let mut col = 0usize; // chars emitted (tab stops are approximate for wide chars)
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => {
                if let Some(params) = skip_escape(&mut chars) {
                    let mut next = *style;
                    apply_sgr(&params, &mut next);
                    if next != *style {
                        flush(&mut spans, &mut buf, *style);
                        *style = next;
                    }
                }
            }
            '\t' => {
                let n = 8 - (col % 8);
                if col + n <= MAX_LINE_CHARS {
                    buf.extend(std::iter::repeat_n(' ', n));
                }
                col += n;
            }
            c if c.is_control() => {}
            c => {
                if col < MAX_LINE_CHARS {
                    buf.push(c);
                }
                col += 1;
            }
        }
    }
    flush(&mut spans, &mut buf, *style);
    Line::from(spans)
}

/// Skip the escape sequence after an ESC, whole: a CSI up to its final
/// byte, a string (OSC, DCS, SOS, PM, APC) up to BEL or ST (`ESC \`), an
/// nF sequence (`ESC ( B`, `ESC # 8`: intermediates, then a final byte),
/// or a single-character escape (`ESC 7`, `ESC =`). An ESC followed by
/// anything else is dropped alone. Returns the parameters of an SGR
/// sequence (`ESC [ … m`).
fn skip_escape(chars: &mut Peekable<Chars<'_>>) -> Option<String> {
    match chars.peek().copied()? {
        '[' => {
            chars.next();
            let mut params = String::new();
            for p in chars.by_ref() {
                if ('\u{40}'..='\u{7e}').contains(&p) {
                    return (p == 'm').then_some(params);
                }
                params.push(p);
            }
        }
        ']' | 'P' | 'X' | '^' | '_' => {
            chars.next();
            while let Some(p) = chars.next() {
                if p == '\u{7}' {
                    break;
                }
                if p == '\u{1b}' {
                    if chars.peek() == Some(&'\\') {
                        chars.next();
                    }
                    break;
                }
            }
        }
        '\u{20}'..='\u{2f}' => {
            while chars
                .next_if(|c| ('\u{20}'..='\u{2f}').contains(c))
                .is_some()
            {}
            chars.next_if(|c| ('\u{30}'..='\u{7e}').contains(c));
        }
        '\u{30}'..='\u{7e}' => {
            chars.next();
        }
        _ => {}
    }
    None
}

fn flush(spans: &mut Vec<Span<'static>>, buf: &mut String, style: Style) {
    if !buf.is_empty() {
        spans.push(Span::styled(std::mem::take(buf), style));
    }
}

fn basic(n: u16) -> Color {
    match n {
        0 => Color::Black,
        1 => Color::Red,
        2 => Color::Green,
        3 => Color::Yellow,
        4 => Color::Blue,
        5 => Color::Magenta,
        6 => Color::Cyan,
        _ => Color::Gray,
    }
}

fn bright(n: u16) -> Color {
    match n {
        0 => Color::DarkGray,
        1 => Color::LightRed,
        2 => Color::LightGreen,
        3 => Color::LightYellow,
        4 => Color::LightBlue,
        5 => Color::LightMagenta,
        6 => Color::LightCyan,
        _ => Color::White,
    }
}

fn indexed(n: u16) -> Option<Color> {
    u8::try_from(n).ok().map(|n| match n {
        0..=7 => basic(u16::from(n)),
        8..=15 => bright(u16::from(n - 8)),
        n => Color::Indexed(n),
    })
}

/// Parse an extended colour (after the 38/48/58 selector).
/// Returns the colour and how many parameters were consumed.
fn extended(rest: &[u16]) -> (Option<Color>, usize) {
    match rest.first() {
        Some(5) => (rest.get(1).and_then(|n| indexed(*n)), 2),
        Some(2) => {
            if rest.len() >= 4 {
                let c = |i: usize| u8::try_from(rest[i]).unwrap_or(255);
                (Some(Color::Rgb(c(1), c(2), c(3))), 4)
            } else {
                (None, rest.len())
            }
        }
        _ => (None, 1),
    }
}

/// Apply one SGR parameter string (`1;38;5;196`, `38:2::1:2:3`, ``) to `style`.
fn apply_sgr(params: &str, style: &mut Style) {
    if params.is_empty() {
        *style = Style::default();
        return;
    }
    // Private/intermediate forms (e.g. `>4;2m`) are not SGR; ignore them.
    if params.starts_with(['<', '=', '>', '?']) {
        return;
    }
    let groups: Vec<&str> = params.split(';').collect();
    let num = |s: &str| s.parse::<u16>().unwrap_or(0);
    let mut i = 0;
    while i < groups.len() {
        let g = groups[i];
        if g.contains(':') {
            // Colon sub-parameters: 38:5:n, 38:2:[cs]:r:g:b, 4:3 ...
            let sub: Vec<&str> = g.split(':').collect();
            let head = num(sub[0]);
            match head {
                38 | 48 | 58 => {
                    let mut vals: Vec<u16> = sub[1..].iter().map(|s| num(s)).collect();
                    // 38:2:<colorspace>:r:g:b has an extra (often empty) field.
                    if vals.first() == Some(&2) && vals.len() >= 5 {
                        vals.remove(1);
                    }
                    let (c, _) = extended(&vals);
                    match head {
                        38 => style.fg = c.or(style.fg),
                        48 => style.bg = c.or(style.bg),
                        _ => {}
                    }
                }
                4 => {
                    if sub.get(1).is_some_and(|v| *v == "0") {
                        *style = style.remove_modifier(Modifier::UNDERLINED);
                    } else {
                        *style = style.add_modifier(Modifier::UNDERLINED);
                    }
                }
                _ => {}
            }
            i += 1;
            continue;
        }
        let n = num(g);
        match n {
            0 => *style = Style::default(),
            1 => *style = style.add_modifier(Modifier::BOLD),
            2 => *style = style.add_modifier(Modifier::DIM),
            3 => *style = style.add_modifier(Modifier::ITALIC),
            4 => *style = style.add_modifier(Modifier::UNDERLINED),
            5 | 6 => *style = style.add_modifier(Modifier::SLOW_BLINK),
            7 => *style = style.add_modifier(Modifier::REVERSED),
            8 => *style = style.add_modifier(Modifier::HIDDEN),
            9 => *style = style.add_modifier(Modifier::CROSSED_OUT),
            21 | 22 => *style = style.remove_modifier(Modifier::BOLD | Modifier::DIM),
            23 => *style = style.remove_modifier(Modifier::ITALIC),
            24 => *style = style.remove_modifier(Modifier::UNDERLINED),
            25 => *style = style.remove_modifier(Modifier::SLOW_BLINK | Modifier::RAPID_BLINK),
            27 => *style = style.remove_modifier(Modifier::REVERSED),
            28 => *style = style.remove_modifier(Modifier::HIDDEN),
            29 => *style = style.remove_modifier(Modifier::CROSSED_OUT),
            30..=37 => style.fg = Some(basic(n - 30)),
            39 => style.fg = None,
            40..=47 => style.bg = Some(basic(n - 40)),
            49 => style.bg = None,
            90..=97 => style.fg = Some(bright(n - 90)),
            100..=107 => style.bg = Some(bright(n - 100)),
            38 | 48 | 58 => {
                let rest: Vec<u16> = groups[i + 1..].iter().map(|s| num(s)).collect();
                let (c, used) = extended(&rest);
                match n {
                    38 => style.fg = c.or(style.fg),
                    48 => style.bg = c.or(style.bg),
                    _ => {}
                }
                i += used;
            }
            _ => {}
        }
        i += 1;
    }
}

/// Plain text of a line (tests and diagnostics).
pub fn plain(line: &Line<'_>) -> String {
    line.spans.iter().map(|s| s.content.as_ref()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_passes_through() {
        let l = parse("hello\nworld");
        assert_eq!(l.len(), 2);
        assert_eq!(plain(&l[0]), "hello");
        assert_eq!(plain(&l[1]), "world");
    }

    #[test]
    fn colours_and_modifiers() {
        let l = parse("a\u{1b}[1;31mred\u{1b}[0m b");
        assert_eq!(l[0].spans.len(), 3);
        assert_eq!(l[0].spans[0].content, "a");
        assert_eq!(l[0].spans[1].content, "red");
        assert_eq!(l[0].spans[1].style.fg, Some(Color::Red));
        assert!(l[0].spans[1].style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(l[0].spans[2].style, Style::default());
    }

    #[test]
    fn extended_colours() {
        let l = parse("\u{1b}[38;5;196mx\u{1b}[48;2;1;2;3my\u{1b}[38:2::9:8:7mz\u{1b}[38:5:4mw");
        let s = &l[0].spans;
        assert_eq!(s[0].style.fg, Some(Color::Indexed(196)));
        assert_eq!(s[1].style.bg, Some(Color::Rgb(1, 2, 3)));
        assert_eq!(s[1].style.fg, Some(Color::Indexed(196)));
        assert_eq!(s[2].style.fg, Some(Color::Rgb(9, 8, 7)));
        assert_eq!(s[3].style.fg, Some(Color::Blue));
    }

    #[test]
    fn style_carries_across_lines_and_resets() {
        let l = parse("\u{1b}[32mgreen\nstill\u{1b}[39m plain");
        assert_eq!(l[1].spans[0].style.fg, Some(Color::Green));
        assert_eq!(l[1].spans[1].style.fg, None);
    }

    #[test]
    fn other_sequences_and_controls_are_dropped() {
        let l = parse("a\u{1b}]8;;http://x\u{7}link\u{1b}]8;;\u{1b}\\b\u{1b}[2Kc\r\u{7}d");
        assert_eq!(plain(&l[0]), "alinkbcd");
        let l = parse("x\ty");
        assert_eq!(plain(&l[0]), "x       y");
        // truncated escape at end of input does not panic
        let l = parse("abc\u{1b}[38;5");
        assert_eq!(plain(&l[0]), "abc");
        let l = parse("abc\u{1b}");
        assert_eq!(plain(&l[0]), "abc");
        // malformed numbers
        let l = parse("\u{1b}[38;2;999;1mq\u{1b}[;;;mr\u{1b}[>4;2ms");
        assert_eq!(plain(&l[0]), "qrs");
    }

    #[test]
    fn escape_sequences_are_dropped_whole() {
        for (input, want) in [
            ("a\u{1b}(Bb", "ab"),
            ("a\u{1b})0b", "ab"),
            ("a\u{1b}#8b", "ab"),
            ("a\u{1b}%Gb", "ab"),
            ("a\u{1b}7b\u{1b}8c", "abc"),
            ("a\u{1b}Pq#0;2;0;0;0\u{1b}\\b", "ab"),
            ("a\u{1b}_payload\u{1b}\\b", "ab"),
            ("a\u{1b}^privacy\u{7}b", "ab"),
            ("a\u{1b}Xsos\u{1b}\\b", "ab"),
            // an ESC before something that starts no sequence goes alone
            ("a\u{1b}日b", "a日b"),
            ("a\u{1b}\u{1b}[1mb", "ab"),
            // unterminated: the rest of the line
            ("a\u{1b}Pq never ends", "a"),
            ("a\u{1b}(", "a"),
            ("a\u{1b}(\u{e9}b", "a\u{e9}b"),
        ] {
            assert_eq!(plain(&parse(input)[0]), want, "{input:?}");
        }
        // an SGR after a designator still applies
        let l = parse("\u{1b}(B\u{1b}[31mred");
        assert_eq!(l[0].spans[0].style.fg, Some(Color::Red));
    }

    #[test]
    fn very_long_lines_are_capped() {
        let long = "x".repeat(10_000);
        let l = parse(&long);
        assert_eq!(plain(&l[0]).chars().count(), MAX_LINE_CHARS);
    }

    /// The text may come from another machine: whatever it holds, one line
    /// comes out per line that went in, no control character reaches a
    /// span (a terminal would act on it), and no line outgrows its limit.
    /// Generated from the pieces escape sequences are made of (fixed seeds).
    #[test]
    fn any_mix_of_escape_pieces_gives_bounded_lines_without_controls() {
        const PIECES: &[&str] = &[
            "\u{1b}",
            "[",
            "]",
            "P",
            "X",
            "^",
            "_",
            "(",
            "#",
            "%",
            " ",
            "/",
            ";",
            ":",
            "?",
            ">",
            "0",
            "1",
            "38",
            "48",
            "5",
            "2",
            "999",
            "99999999999999999999",
            "m",
            "K",
            "H",
            "~",
            "\u{7}",
            "\\",
            "\n",
            "\r",
            "\t",
            "\u{8}",
            "\u{0}",
            "\u{7f}",
            "\u{9b}",
            "\u{9d}",
            "\u{85}",
            "a",
            "é",
            "日",
            "e\u{301}",
            "\u{202e}",
            "\u{2028}",
            "\u{feff}",
        ];
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x
        };
        for round in 0..2000 {
            let len = (next() % 60) as usize;
            let mut text = String::new();
            for _ in 0..len {
                text.push_str(PIECES[(next() % PIECES.len() as u64) as usize]);
            }
            if round % 50 == 0 {
                // a long line among them
                text.push_str(&"\t日".repeat(700));
            }
            let lines = parse(&text);
            assert_eq!(lines.len(), text.split('\n').count(), "{text:?}");
            for l in &lines {
                let p = plain(l);
                assert!(!p.chars().any(char::is_control), "{text:?} gave {p:?}");
                assert!(p.chars().count() <= MAX_LINE_CHARS, "{text:?}");
            }
        }
    }
}
