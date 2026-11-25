//! Reading the TUI's selection off a tmux screen captured with escapes
//! (`capture-pane -e`). The session list has no marker: NO_COLOR draws the
//! selection as a reverse-video bar up to the list's right edge.
#![allow(dead_code)]

/// The characters of `line` (with SGR escapes), each with whether it is
/// drawn in reverse video. A sequence counts by the state it leaves.
pub fn sgr_cells(line: &str) -> Vec<(char, bool)> {
    let (mut out, mut on, mut rest) = (Vec::new(), false, line);
    while let Some(c) = rest.chars().next() {
        if let Some(r) = rest.strip_prefix("\u{1b}[") {
            if let Some(n) = r.find(|c: char| ('\u{40}'..='\u{7e}').contains(&c)) {
                let mut ps = r[..n].split(';');
                while let Some(p) = ps.next() {
                    match p {
                        "7" => on = true,
                        "" | "0" | "27" => on = false,
                        // an extended colour: its arguments are no attributes
                        "38" | "48" | "58" => {
                            let skip = if ps.next() == Some("2") { 3 } else { 1 };
                            for _ in 0..skip {
                                ps.next();
                            }
                        }
                        _ => {}
                    }
                }
                rest = &r[n + 1..];
                continue;
            }
        }
        out.push((c, on));
        rest = &rest[c.len_utf8()..];
    }
    out
}

/// The display column of `cells[i]` (measured on the text before it, so a
/// grapheme of several characters, as a ZWJ emoji, counts once).
fn column(cells: &[(char, bool)], i: usize) -> usize {
    let before: String = cells[..i].iter().map(|(c, _)| c).collect();
    agent_swarm::core::text::width(&before)
}

/// The index of the selected list row's line in `screen` (captured with
/// escapes): the line with a reverse-video run that ends at the divider
/// `│` (in the column of the section titles' `┬`) or, without a preview,
/// at the line's end. Chips are reverse video too, but end before other
/// text; the preview's start right of the divider.
pub fn selected_index(screen: &str) -> Option<usize> {
    let rows: Vec<Vec<(char, bool)>> = screen.lines().map(sgr_cells).collect();
    let titles = rows.iter().position(|r| {
        let t: String = r.iter().map(|(c, _)| c).collect();
        t.contains("SESSIONS")
    });
    let divider = titles.and_then(|t| {
        let r = &rows[t];
        r.iter().position(|(c, _)| *c == '┬').map(|i| column(r, i))
    });
    let first = titles.map_or(0, |t| t + 1);
    (first..rows.len()).find(|&y| {
        let r = &rows[y];
        (0..r.len()).any(|i| {
            let next = r.get(i + 1);
            r[i].1
                && next.is_none_or(|n| !n.1)
                && match (divider, next) {
                    (Some(d), Some(('│', _))) => column(r, i + 1) == d,
                    (None, None) => true,
                    _ => false,
                }
        })
    })
}

/// The selected list row of `screen` (captured with escapes) as plain
/// text; "" if there is none.
pub fn selected_row(screen: &str) -> String {
    selected_index(screen)
        .and_then(|y| screen.lines().nth(y))
        .map(|l| sgr_cells(l).into_iter().map(|(c, _)| c).collect())
        .unwrap_or_default()
}
