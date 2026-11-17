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

/// Whether a session's process runs, as `session show` found it: by its
/// tmux pane ([`crate::core::Context::is_running`]), the fact start, attach
/// and `recover` decide by, never by the status word.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaneState {
    /// Its pane is live: it runs (whatever the status says).
    Live,
    /// No live pane: none, or a dead one kept after its process exited.
    NotLive,
    /// tmux could not be asked (why): whether it runs is unknown.
    Unknown(String),
}

impl PaneState {
    pub fn from_result<E: std::fmt::Display>(r: Result<bool, E>) -> PaneState {
        match r {
            Ok(true) => PaneState::Live,
            Ok(false) => PaneState::NotLive,
            Err(e) => PaneState::Unknown(e.to_string().trim().to_string()),
        }
    }

    /// For `--json`: true / false, null when unknown.
    pub fn live(&self) -> Option<bool> {
        match self {
            PaneState::Live => Some(true),
            PaneState::NotLive => Some(false),
            PaneState::Unknown(_) => None,
        }
    }

    /// Why it is unknown (`--json`).
    pub fn error(&self) -> Option<&str> {
        match self {
            PaneState::Unknown(e) => Some(e),
            _ => None,
        }
    }
}

/// The "meant to run" line of `session show`: whether the session is meant
/// to run (`desired_running`), and what that means now. Whether it runs is
/// decided by its pane, as start, attach and `recover` decide; `deaths`
/// (newest first) tell whether `recover` would leave it stopped.
pub fn meant_to_run(s: &Session, pane: &PaneState, deaths: &[DeathRecord]) -> String {
    let yn = if s.desired_running { "yes" } else { "no" };
    let id = s.short_id();
    let attach = format!("attach with `agent-swarm session attach {id}`");
    let what = match pane {
        PaneState::Unknown(e) => format!("state unknown: tmux could not be asked: {e}"),
        PaneState::Live if s.status.is_live() => format!("running; {attach}"),
        PaneState::Live => format!(
            "running although the status is {}: its pane is live; {attach}",
            s.status
        ),
        PaneState::NotLive if s.archived_at.is_some() => {
            format!("not running; archived: `agent-swarm session unarchive {id}` to start it again")
        }
        // A launch whose end is not recorded: still creating its tmux
        // session, or ended since the last status pass.
        PaneState::NotLive if s.status.is_live() => format!(
            "no live pane although the status is {}: still starting, or it ended and the next \
             status pass records how",
            s.status
        ),
        PaneState::NotLive if !s.desired_running => "not running".to_string(),
        PaneState::NotLive if crate::core::recover::skip_reason(s, deaths).is_some() => format!(
            "not running; `agent-swarm recover` leaves it stopped: it died within {} s of \
             starting twice in a row",
            crate::core::death::FAST_DEATH_MS / 1000
        ),
        PaneState::NotLive => "not running: `agent-swarm recover` restarts it".to_string(),
    };
    format!("{yn} ({what})")
}

/// Multi-line detail view of one session. `pane`: whether it runs (see
/// [`meant_to_run`]); `deaths`: its newest death records, newest first.
pub fn session_details(s: &Session, pane: &PaneState, deaths: &[DeathRecord], now: i64) -> String {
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
    if let Some(f) = &s.fork_from {
        kv("fork of", format!("{f} (its next start forks it)"));
    }
    kv("created", format!("{} ago", format_age(s.created_at, now)));
    if let Some(a) = s.last_activity_at {
        kv("last activity", format!("{} ago", format_age(a, now)));
    }
    kv("meant to run", meant_to_run(s, pane, deaths));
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

    fn fast_death(launch_gen: i64) -> DeathRecord {
        DeathRecord {
            id: launch_gen,
            session_id: "abcdef0123456789".into(),
            launch_gen,
            cause: crate::core::death::Cause::ServerGone,
            exit_status: None,
            exit_signal: None,
            started_at: None,
            died_at: None,
            detected_at: 0,
            uptime_ms: Some(100),
            fast: true,
            summary: "died fast".into(),
            tail: None,
            unit: None,
            server_unit: None,
        }
    }

    /// The "meant to run" line says what the pane says, never what the
    /// status word alone suggests.
    #[test]
    fn meant_to_run_is_worded_by_the_pane() {
        use crate::core::db::tests::sample;
        let mut s = sample("abcdef0123456789", "alpha");
        s.desired_running = true;
        s.status = Status::Error;
        let line = |s: &Session, p: &PaneState| meant_to_run(s, p, &[]);

        // the bug: an error status whose process still runs
        assert_eq!(
            line(&s, &PaneState::Live),
            "yes (running although the status is error: its pane is live; \
             attach with `agent-swarm session attach abcdef01`)"
        );
        // a live status with a live pane
        let mut idle = s.clone();
        idle.status = Status::Idle;
        assert_eq!(
            line(&idle, &PaneState::Live),
            "yes (running; attach with `agent-swarm session attach abcdef01`)"
        );
        // no live pane, meant to run: recover restarts it
        assert_eq!(
            line(&s, &PaneState::NotLive),
            "yes (not running: `agent-swarm recover` restarts it)"
        );
        // ... unless it died fast twice in a row (recover's own rule)
        let mut twice = s.clone();
        twice.launch_gen = 3;
        twice.ended_gen = 3;
        assert_eq!(
            meant_to_run(&twice, &PaneState::NotLive, &[fast_death(3), fast_death(2)]),
            "yes (not running; `agent-swarm recover` leaves it stopped: it died within 15 s \
             of starting twice in a row)"
        );
        // one fast death is not enough
        assert_eq!(
            meant_to_run(&twice, &PaneState::NotLive, &[fast_death(3)]),
            "yes (not running: `agent-swarm recover` restarts it)"
        );
        // no live pane, not meant to run
        let mut stopped = s.clone();
        stopped.desired_running = false;
        stopped.status = Status::Stopped;
        assert_eq!(line(&stopped, &PaneState::NotLive), "no (not running)");
        // a live pane counts even when not meant to run
        assert_eq!(
            line(&stopped, &PaneState::Live),
            "no (running although the status is stopped: its pane is live; \
             attach with `agent-swarm session attach abcdef01`)"
        );
        // a live status without a live pane: its launch end is not recorded
        assert_eq!(
            line(&idle, &PaneState::NotLive),
            "yes (no live pane although the status is idle: still starting, or it ended \
             and the next status pass records how)"
        );
        // archived
        let mut archived = s.clone();
        archived.archived_at = Some(5);
        archived.desired_running = false;
        assert_eq!(
            line(&archived, &PaneState::NotLive),
            "no (not running; archived: `agent-swarm session unarchive abcdef01` to start it again)"
        );
        // tmux could not be asked: unknown, never "not running"
        let unknown = PaneState::Unknown("tmux list-panes failed: Permission denied".into());
        for sess in [&s, &idle, &stopped, &archived] {
            let l = line(sess, &unknown);
            assert!(
                l.ends_with(
                    "(state unknown: tmux could not be asked: tmux list-panes failed: \
                     Permission denied)"
                ),
                "{l}"
            );
            assert!(!l.contains("not running") && !l.contains("recover"), "{l}");
        }
    }

    #[test]
    fn pane_state_from_the_core_answer() {
        let ok: Result<bool, String> = Ok(true);
        assert_eq!(PaneState::from_result(ok), PaneState::Live);
        assert_eq!(PaneState::Live.live(), Some(true));
        assert_eq!(PaneState::Live.error(), None);
        let no: Result<bool, String> = Ok(false);
        assert_eq!(PaneState::from_result(no), PaneState::NotLive);
        assert_eq!(PaneState::NotLive.live(), Some(false));
        let err: Result<bool, String> = Err("tmux timed out\n".into());
        let p = PaneState::from_result(err);
        assert_eq!(p, PaneState::Unknown("tmux timed out".into()));
        assert_eq!(p.live(), None);
        assert_eq!(p.error(), Some("tmux timed out"));
    }

    /// The whole detail view of an error session with a live pane.
    #[test]
    fn details_of_an_error_session_whose_pane_is_live() {
        use crate::core::db::tests::sample;
        let mut s = sample("abcdef0123456789", "alpha");
        s.desired_running = true;
        s.status = Status::Error;
        s.status_detail = Some("api error: overloaded".into());
        let t = session_details(&s, &PaneState::Live, &[], 10_000);
        assert!(t.contains("status         error ("), "{t}");
        assert!(
            t.contains(
                "meant to run   yes (running although the status is error: its pane is live; \
                 attach with `agent-swarm session attach abcdef01`)\n"
            ),
            "{t}"
        );
        assert!(!t.contains("not running"), "{t}");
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
