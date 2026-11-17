//! Plain-text rendering helpers for the CLI.

use std::collections::HashMap;
use std::io::IsTerminal;

use crate::core::agent_deck::{Action, ImportReport};
use crate::core::death::DeathRecord;
use crate::core::model::{Session, Status};
use crate::core::text::{pad_right, truncate, truncate_start, width};
use crate::core::util::{format_age, format_duration_ms, no_color, short_id, tilde_home};

/// `s` with every control character shown as an escape (`\u{1b}`):
/// titles, paths, group names and recorded text can contain anything, and
/// must never reach the terminal as escape sequences.
pub fn clean(s: &str) -> std::borrow::Cow<'_, str> {
    if !s.chars().any(char::is_control) {
        return std::borrow::Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        if c.is_control() {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    std::borrow::Cow::Owned(out)
}

/// Whether to emit ANSI colours on stdout.
pub fn color_enabled() -> bool {
    !no_color() && std::io::stdout().is_terminal()
}

pub fn status_colored(s: Status, color: bool) -> String {
    if !color {
        return s.as_str().to_string();
    }
    let code = match s {
        Status::Running => "32",
        Status::Waiting => "33;1",
        Status::Idle => "0",
        Status::Starting => "36",
        Status::Stopped => "90",
        Status::Error => "31;1",
    };
    format!("\x1b[{code}m{}\x1b[0m", s.as_str())
}

/// Render rows as an aligned table. `colored` cells may contain ANSI codes;
/// widths are terminal cells computed on `plain` (CJK titles line up).
pub fn table(headers: &[&str], rows: &[Vec<(String, String)>]) -> String {
    let n = headers.len();
    let mut widths: Vec<usize> = headers.iter().map(|h| width(h)).collect();
    for r in rows {
        for (i, (plain, _)) in r.iter().enumerate().take(n) {
            widths[i] = widths[i].max(width(plain));
        }
    }
    let mut out = String::new();
    let header: Vec<String> = headers
        .iter()
        .enumerate()
        .map(|(i, h)| pad_right(h, widths[i]))
        .collect();
    out.push_str(header.join("  ").trim_end());
    out.push('\n');
    for r in rows {
        let mut line = String::new();
        for (i, (plain, shown)) in r.iter().enumerate().take(n) {
            if i > 0 {
                line.push_str("  ");
            }
            line.push_str(shown);
            if i + 1 < n {
                let pad = widths[i].saturating_sub(width(plain));
                line.push_str(&" ".repeat(pad));
            }
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

/// Short reason a stopped/errored session is down: the end of its last
/// launch when recorded, else its status detail ("by user", "new", ...).
/// Empty for live sessions.
pub fn reason(s: &Session, last_death: Option<&DeathRecord>) -> String {
    if s.status.is_live() {
        return String::new();
    }
    if let Some(d) = last_death.filter(|d| d.launch_gen == s.launch_gen) {
        return d.short_label();
    }
    match s.status_detail.as_deref() {
        Some("stopped by user") => "by user".into(),
        Some("created") => "new".into(),
        Some(d) if d.starts_with("imported") => "imported".into(),
        Some(d) => truncate(d, 24).into_owned(),
        None => String::new(),
    }
}

/// The session table used by `list` and `session children`.
pub fn sessions_table(
    sessions: &[Session],
    last_deaths: &HashMap<String, DeathRecord>,
    now: i64,
) -> String {
    let color = color_enabled();
    let rows: Vec<Vec<(String, String)>> = sessions
        .iter()
        .map(|s| {
            let cell = |v: String| (v.clone(), v);
            let status_plain = s.status.as_str().to_string();
            let why = clean(&reason(s, last_deaths.get(&s.id))).into_owned();
            vec![
                cell(short_id(&s.id).to_string()),
                cell(truncate(&clean(&s.title), 40).into_owned()),
                cell(clean(s.group.as_deref().unwrap_or("-")).into_owned()),
                cell(clean(s.tool.as_str()).into_owned()),
                (status_plain, status_colored(s.status, color)),
                cell(if why.is_empty() { "-".into() } else { why }),
                cell(format_age(s.status_updated_at, now)),
                cell(truncate_start(&clean(&tilde_home(&s.path)), 50).into_owned()),
            ]
        })
        .collect();
    table(
        &[
            "ID", "TITLE", "GROUP", "TOOL", "STATUS", "REASON", "SINCE", "PATH",
        ],
        &rows,
    )
}

/// Death records of one session, newest first, for `session show`.
pub fn deaths_section(deaths: &[DeathRecord], now: i64, with_tail: bool) -> String {
    let mut out = String::new();
    if deaths.is_empty() {
        return out;
    }
    out.push_str("\nhow its launches ended (newest first):\n");
    for (i, d) in deaths.iter().enumerate() {
        out.push_str(&format!(
            "  {} ago  launch #{}  {}{}\n",
            format_age(d.at(), now),
            d.launch_gen,
            clean(&d.summary),
            match &d.unit {
                Some(u) => format!("  [{}]", clean(u)),
                None => String::new(),
            }
        ));
        if i == 0 && with_tail {
            if let Some(t) = d.tail.as_deref().filter(|t| !t.trim().is_empty()) {
                out.push_str("  last output:\n");
                for l in t.lines() {
                    out.push_str(&format!("  │ {}\n", clean(l)));
                }
            }
        }
    }
    out
}

/// Multi-line detail view of one session.
pub fn session_details(s: &Session, now: i64) -> String {
    let mut out = String::new();
    let mut kv = |k: &str, v: String| out.push_str(&format!("{k:<14} {}\n", clean(&v)));
    kv("id", s.id.clone());
    kv("title", s.title.clone());
    kv(
        "status",
        format!(
            "{} ({} ago, via {}){}",
            s.status,
            format_age(s.status_updated_at, now),
            s.status_source,
            s.status_detail
                .as_deref()
                .map(|d| format!(": {d}"))
                .unwrap_or_default()
        ),
    );
    kv("tool", s.tool.as_str().to_string());
    kv("path", s.path.clone());
    kv("group", s.group.clone().unwrap_or_else(|| "-".into()));
    kv("account", s.account.clone().unwrap_or_else(|| "-".into()));
    kv("parent", s.parent_id.clone().unwrap_or_else(|| "-".into()));
    kv("tmux session", s.tmux_session.clone());
    if let Some(t) = &s.tool_session_id {
        kv(
            "conversation",
            format!("{t}{}", if s.tool_resumable { " (resumable)" } else { "" }),
        );
    }
    kv("created", format!("{} ago", format_age(s.created_at, now)));
    if let Some(a) = s.last_activity_at {
        kv("last activity", format!("{} ago", format_age(a, now)));
    }
    kv(
        "meant to run",
        if s.desired_running {
            if s.status.is_live() {
                "yes".to_string()
            } else {
                "yes (not running: `agent-swarm recover` restarts it)".to_string()
            }
        } else {
            "no".to_string()
        },
    );
    if s.launch_gen > 0 {
        let mut l = format!("#{}", s.launch_gen);
        if let Some(t) = s.started_at {
            l.push_str(&format!(", started {} ago", format_age(t, now)));
            if s.launch_open() {
                l.push_str(&format!(" (up {})", format_duration_ms(now - t)));
            }
        }
        if let Some(u) = s.launch_unit.as_deref().filter(|u| !u.is_empty()) {
            l.push_str(&format!(", pane unit {u}"));
        }
        if let Some(u) = s.launch_server_unit.as_deref() {
            l.push_str(&format!(", server unit {u}"));
        }
        kv("launch", l);
    }
    out
}

/// Text report of `import agent-deck`.
pub fn import_report(r: &ImportReport, config_file: &std::path::Path) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "agent-deck database: {}{}\n",
        r.source,
        r.source_schema
            .as_deref()
            .map(|v| format!(" (schema {v})"))
            .unwrap_or_default()
    ));
    if r.dry_run {
        out.push_str("dry run: nothing was written\n");
    }
    out.push('\n');
    let rows: Vec<Vec<(String, String)>> = r
        .entries
        .iter()
        .map(|e| {
            let cell = |v: String| (v.clone(), v);
            let action = match (e.action, r.dry_run) {
                (Action::Imported, true) => "would import",
                (Action::Imported, false) => "imported",
                (Action::Updated, true) => "would update",
                (Action::Updated, false) => "updated",
                (Action::Unchanged, _) => "unchanged",
                (Action::Skipped, _) => "skipped",
            };
            let title = e.title.clone().unwrap_or_else(|| e.source_title.clone());
            let conv = match &e.conversation {
                Some(c) => format!(
                    "{} ({})",
                    short_id(c),
                    if e.resumable { "resume" } else { "new" }
                ),
                None => "-".into(),
            };
            let mut details: Vec<String> = e.reason.iter().cloned().collect();
            details.extend(e.notes.iter().cloned());
            vec![
                cell(action.to_string()),
                cell(truncate(&clean(&title), 40).into_owned()),
                cell(clean(&e.source_tool).into_owned()),
                cell(clean(e.group.as_deref().unwrap_or("-")).into_owned()),
                cell(conv),
                cell(clean(&details.join("; ")).into_owned()),
            ]
        })
        .collect();
    if rows.is_empty() {
        out.push_str("agent-deck has no sessions\n");
    } else {
        out.push_str(&table(
            &[
                "ACTION",
                "TITLE",
                "TOOL",
                "GROUP",
                "CONVERSATION",
                "DETAILS",
            ],
            &rows,
        ));
    }
    if !r.warnings.is_empty() {
        out.push_str("\nwarnings:\n");
        for w in &r.warnings {
            out.push_str(&format!("  - {}\n", clean(w)));
        }
    }
    let s = &r.summary;
    out.push_str(&format!(
        "\n{}{} imported, {} updated, {} unchanged, {} skipped (of {} agent-deck sessions); {} new groups\n",
        if r.dry_run { "would be: " } else { "" },
        s.imported,
        s.updated,
        s.unchanged,
        s.skipped,
        s.total,
        r.groups_created.len()
    ));
    if s.renamed > 0 {
        out.push_str(&format!(
            "{} {} earlier import(s) back to their agent-deck title:\n",
            if r.dry_run { "would rename" } else { "renamed" },
            s.renamed
        ));
        for e in &r.entries {
            if let (Some(from), Some(to)) = (&e.renamed_from, &e.title) {
                out.push_str(&format!("  {} -> {}\n", clean(from), clean(to)));
            }
        }
    }
    if let Some(t) = &r.accounts_toml {
        out.push_str(&format!(
            "\nagent-deck account profiles missing from {} (add them, then import again):\n{t}",
            config_file.display()
        ));
    }
    if r.dry_run {
        out.push_str("\nRun again without --dry-run to import.\n");
    } else if s.imported > 0 {
        out.push_str(
            "\nImported sessions are stopped. Before `agent-swarm session start <title>`, stop the same \
             session in agent-deck: one Claude conversation must never run in both.\n",
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_alignment() {
        let rows = vec![
            vec![
                ("a".to_string(), "a".to_string()),
                ("xyz".to_string(), "\x1b[1mxyz\x1b[0m".to_string()),
            ],
            vec![
                ("long".to_string(), "long".to_string()),
                ("b".to_string(), "b".to_string()),
            ],
        ];
        let t = table(&["H1", "H2"], &rows);
        let lines: Vec<&str> = t.lines().collect();
        assert_eq!(lines[0], "H1    H2");
        assert_eq!(lines[1], "a     \x1b[1mxyz\x1b[0m");
        assert_eq!(lines[2], "long  b");
    }

    #[test]
    fn cjk_titles_line_up() {
        let cell = |s: &str| (s.to_string(), s.to_string());
        let rows = vec![
            vec![cell("日本語"), cell("x")],
            vec![cell("abc"), cell("y")],
        ];
        let t = table(&["TITLE", "NEXT"], &rows);
        let col = |l: &str, needle: &str| {
            let i = l.find(needle).unwrap();
            width(&l[..i])
        };
        let lines: Vec<&str> = t.lines().collect();
        assert_eq!(col(lines[0], "NEXT"), col(lines[1], "x"));
        assert_eq!(col(lines[1], "x"), col(lines[2], "y"));
    }

    #[test]
    fn reasons() {
        use crate::core::db::tests::sample;
        let mut s = sample("a", "a");
        s.status_detail = Some("stopped by user".into());
        assert_eq!(reason(&s, None), "by user");
        s.status_detail = Some("created".into());
        assert_eq!(reason(&s, None), "new");
        s.status = Status::Idle;
        assert_eq!(reason(&s, None), "");
    }
}
