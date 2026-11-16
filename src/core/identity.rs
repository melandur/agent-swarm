//! The short identity file appended to a Claude session's system prompt.

use std::path::Path;

use crate::core::model::Session;
use crate::core::util::sh_quote;

/// Marker a child agent prints as the last line of its final message when a
/// delegated task is complete. The Stop hook looks for it in
/// `last_assistant_message` and posts a `done` item to the parent's inbox.
pub const DONE_SENTINEL: &str = "===AGENT_SWARM_DONE===";

/// Render identity.md for `session`.
pub fn render(session: &Session, parent: Option<&Session>, exe: &Path) -> String {
    let bin = sh_quote(&exe.to_string_lossy());
    let id = &session.id;
    let mut s = String::new();
    s.push_str("# agent-swarm session\n\n");
    s.push_str(
        "You are running inside agent-swarm, a terminal session manager that runs several \
         coding agents side by side in tmux. Use the commands below to coordinate with other sessions.\n\n",
    );
    s.push_str(&format!("- Session id: {id}\n"));
    s.push_str(&format!("- Title: {}\n", session.title));
    s.push_str(&format!(
        "- Group: {}\n",
        session.group.as_deref().unwrap_or("(none)")
    ));
    match parent {
        Some(p) => s.push_str(&format!("- Parent session: {} ({})\n", p.id, p.title)),
        None => s.push_str("- Parent session: (none)\n"),
    }
    s.push_str(&format!("- Working directory: {}\n\n", session.path));
    s.push_str("## Commands\n\n");
    s.push_str(&format!("- List sessions: `{bin} list`\n"));
    s.push_str(&format!(
        "- Message another session (types into its prompt): `{bin} session send <id|title> \"message\"`\n"
    ));
    s.push_str(&format!(
        "- Read another session's recent output: `{bin} session output <id|title> --lines 80`\n"
    ));
    s.push_str(&format!(
        "- Start a child session with a task: `{bin} launch <path> -t <title> --message \"task\"` \
         (it is linked to you as its parent automatically)\n"
    ));
    s.push_str(&format!("- Your children: `{bin} session children {id}`\n"));
    s.push_str(&format!(
        "- Your inbox (completion/exit events from children): `{bin} inbox drain {id}`\n\n"
    ));
    s.push_str("## Completion protocol\n\n");
    s.push_str(
        "When you finish a task that was delegated to you by a parent session, end your final \
         message with exactly one line in this format (status is ok or fail, summary is one line):\n\n",
    );
    s.push_str(&format!(
        "{DONE_SENTINEL} status=<ok|fail> summary=<one-line summary>\n\n"
    ));
    s.push_str(
        "If you are blocked and need something from your parent, put it on a line starting \
         with `NEED:` in your final message; it is forwarded to the parent as urgent.\n\n",
    );
    s.push_str(
        "Text typed into your prompt by another session starts with `[agent-swarm from:<session id>]`; \
         reply to it with `session send <session id> \"...\"`.\n",
    );
    s
}

/// A parsed completion sentinel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoneMarker {
    pub ok: bool,
    pub summary: String,
}

/// Find the last completion sentinel line in `text`.
pub fn parse_done(text: &str) -> Option<DoneMarker> {
    text.lines().rev().find_map(|line| {
        let rest = line.trim().strip_prefix(DONE_SENTINEL)?.trim();
        let rest = rest.strip_prefix("status=")?;
        let (status, tail) = match rest.split_once(char::is_whitespace) {
            Some((s, t)) => (s, t.trim()),
            None => (rest, ""),
        };
        let ok = match status {
            "ok" => true,
            "fail" => false,
            _ => return None,
        };
        let summary = tail
            .strip_prefix("summary=")
            .unwrap_or(tail)
            .trim()
            .to_string();
        Some(DoneMarker { ok, summary })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::db::tests::sample;

    #[test]
    fn render_contains_essentials() {
        let mut s = sample("abc-123", "worker");
        s.group = Some("g".into());
        let p = sample("par-1", "boss");
        let text = render(&s, Some(&p), Path::new("/usr/bin/agent-swarm"));
        assert!(text.contains("Session id: abc-123"));
        assert!(text.contains("Title: worker"));
        assert!(text.contains("Group: g"));
        assert!(text.contains("Parent session: par-1 (boss)"));
        assert!(text.contains("/usr/bin/agent-swarm session send"));
        assert!(text.contains("===AGENT_SWARM_DONE=== status=<ok|fail> summary="));
        assert!(text.contains("`NEED:`"));
        assert!(text.contains("[agent-swarm from:<session id>]"));
        // the identity text itself never triggers the hooks' detectors
        assert!(parse_done(&text).is_none());
        assert!(crate::core::hook::detect_urgent(&text, false).is_none());
    }

    #[test]
    fn parse_sentinel() {
        let m = parse_done("all good\n===AGENT_SWARM_DONE=== status=ok summary=fixed the bug\n")
            .unwrap();
        assert!(m.ok);
        assert_eq!(m.summary, "fixed the bug");
        let m = parse_done("  ===AGENT_SWARM_DONE=== status=fail summary=tests red  ").unwrap();
        assert!(!m.ok);
        assert_eq!(m.summary, "tests red");
        let m = parse_done("===AGENT_SWARM_DONE=== status=ok").unwrap();
        assert_eq!(m.summary, "");
        assert!(parse_done("nothing here").is_none());
        assert!(parse_done("===AGENT_SWARM_DONE=== status=maybe summary=x").is_none());
        // the template line itself is not a marker
        assert!(parse_done("===AGENT_SWARM_DONE=== status=<ok|fail> summary=<...>").is_none());
    }
}
