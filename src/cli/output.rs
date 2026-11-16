//! Plain-text rendering helpers for the CLI.

use std::io::IsTerminal;

use crate::core::agent_deck::{Action, ImportReport};
use crate::core::model::{Session, Status};
use crate::core::util::{format_age, home_dir, short_id, truncate};

/// Whether to emit ANSI colours on stdout.
pub fn color_enabled() -> bool {
    std::env::var_os("NO_COLOR").is_none() && std::io::stdout().is_terminal()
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

/// Replace a leading $HOME with `~`.
pub fn tilde_path(p: &str) -> String {
    if let Some(h) = home_dir() {
        let h = h.to_string_lossy();
        if let Some(rest) = p.strip_prefix(&*h) {
            if rest.is_empty() || rest.starts_with('/') {
                return format!("~{rest}");
            }
        }
    }
    p.to_string()
}

/// Render rows as an aligned table. `colored` cells may contain ANSI codes;
/// widths are computed on `plain`.
pub fn table(headers: &[&str], rows: &[Vec<(String, String)>]) -> String {
    let n = headers.len();
    let mut widths: Vec<usize> = headers.iter().map(|h| h.chars().count()).collect();
    for r in rows {
        for (i, (plain, _)) in r.iter().enumerate().take(n) {
            widths[i] = widths[i].max(plain.chars().count());
        }
    }
    let mut out = String::new();
    let header: Vec<String> = headers
        .iter()
        .enumerate()
        .map(|(i, h)| format!("{h:<w$}", w = widths[i]))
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
                let pad = widths[i].saturating_sub(plain.chars().count());
                line.push_str(&" ".repeat(pad));
            }
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

/// The session table used by `list` and `session children`.
pub fn sessions_table(sessions: &[Session], now: i64) -> String {
    let color = color_enabled();
    let rows: Vec<Vec<(String, String)>> = sessions
        .iter()
        .map(|s| {
            let cell = |v: String| (v.clone(), v);
            let status_plain = s.status.as_str().to_string();
            vec![
                cell(short_id(&s.id).to_string()),
                cell(truncate(&s.title, 40)),
                cell(s.group.clone().unwrap_or_else(|| "-".into())),
                cell(s.tool.as_str().to_string()),
                (status_plain, status_colored(s.status, color)),
                cell(format_age(s.status_updated_at, now)),
                cell(truncate(&tilde_path(&s.path), 50)),
            ]
        })
        .collect();
    table(
        &["ID", "TITLE", "GROUP", "TOOL", "STATUS", "SINCE", "PATH"],
        &rows,
    )
}

/// Multi-line detail view of one session.
pub fn session_details(s: &Session, now: i64) -> String {
    let mut out = String::new();
    let mut kv = |k: &str, v: String| out.push_str(&format!("{k:<14} {v}\n"));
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
                cell(truncate(&title, 40)),
                cell(e.source_tool.clone()),
                cell(e.group.clone().unwrap_or_else(|| "-".into())),
                cell(conv),
                cell(details.join("; ")),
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
            out.push_str(&format!("  - {w}\n"));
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
}
