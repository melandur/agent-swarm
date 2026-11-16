//! Which processes have a given Claude conversation open.
//!
//! A Claude Code conversation (`--session-id <uuid>` / `--resume <uuid>`) must
//! never run in two processes at once: both would append to the same
//! transcript. agent-swarm checks this before resuming a conversation, which
//! matters while it runs side by side with agent-deck after an import.
//!
//! Linux only: reads `/proc/<pid>/cmdline` (and `environ` of matches) of the
//! user's processes. On systems without `/proc` nothing is ever found.

use std::collections::HashMap;
use std::path::Path;

/// A process that has a Claude conversation open.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Holder {
    pub pid: u32,
    /// Program name (basename of argv[0]).
    pub program: String,
    /// `AGENT_SWARM_SESSION_ID` from the process environment, when readable.
    pub agent_swarm_session: Option<String>,
}

/// Canonical (lowercase) uuid, if `s` is one.
pub fn as_uuid(s: &str) -> Option<String> {
    let b = s.as_bytes();
    if b.len() != 36 {
        return None;
    }
    for (i, c) in b.iter().enumerate() {
        let ok = match i {
            8 | 13 | 18 | 23 => *c == b'-',
            _ => c.is_ascii_hexdigit(),
        };
        if !ok {
            return None;
        }
    }
    Some(s.to_ascii_lowercase())
}

/// Conversation ids a command line opens: `--resume <uuid>`, `-r <uuid>`,
/// `--session-id <uuid>` (also `--flag=<uuid>`), whether given as separate
/// arguments or inside one `sh -c "..."` string.
pub fn conversations_in_cmdline<S: AsRef<str>>(args: &[S]) -> Vec<String> {
    let mut words: Vec<&str> = Vec::new();
    for a in args {
        words.extend(a.as_ref().split_whitespace());
    }
    let mut out = Vec::new();
    for (i, w) in words.iter().enumerate() {
        let w = w.trim_matches(|c| c == '"' || c == '\'');
        let value = if let Some((flag, v)) = w.split_once('=') {
            matches!(flag, "--resume" | "--session-id").then_some(v)
        } else if matches!(w, "--resume" | "-r" | "--session-id") {
            words.get(i + 1).copied()
        } else {
            None
        };
        if let Some(id) = value
            .map(|v| v.trim_matches(|c| c == '"' || c == '\''))
            .and_then(as_uuid)
        {
            if !out.contains(&id) {
                out.push(id);
            }
        }
    }
    out
}

fn read_args(path: &Path) -> Option<Vec<String>> {
    let raw = std::fs::read(path).ok()?;
    if raw.is_empty() {
        return None;
    }
    Some(
        raw.split(|b| *b == 0)
            .filter(|a| !a.is_empty())
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .collect(),
    )
}

fn env_var(pid: u32, key: &str) -> Option<String> {
    let raw = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    let prefix = format!("{key}=");
    raw.split(|b| *b == 0).find_map(|kv| {
        let kv = String::from_utf8_lossy(kv);
        kv.strip_prefix(&prefix).map(str::to_string)
    })
}

/// Every open conversation on this machine: uuid → processes. One pass over
/// `/proc` (a few ms); never includes this process.
pub fn open_conversations() -> HashMap<String, Vec<Holder>> {
    let mut out: HashMap<String, Vec<Holder>> = HashMap::new();
    let Ok(rd) = std::fs::read_dir("/proc") else {
        return out;
    };
    let me = std::process::id();
    for e in rd.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        if pid == me {
            continue;
        }
        let Some(args) = read_args(&e.path().join("cmdline")) else {
            continue;
        };
        let ids = conversations_in_cmdline(&args);
        if ids.is_empty() {
            continue;
        }
        let holder = Holder {
            pid,
            program: args
                .first()
                .map(|a| a.rsplit('/').next().unwrap_or(a).to_string())
                .unwrap_or_default(),
            agent_swarm_session: env_var(pid, crate::core::launch::ENV_SESSION_ID),
        };
        for id in ids {
            out.entry(id).or_default().push(holder.clone());
        }
    }
    out
}

/// Processes that have conversation `uuid` open.
pub fn conversation_holders(uuid: &str) -> Vec<Holder> {
    let Some(id) = as_uuid(uuid) else {
        return Vec::new();
    };
    open_conversations().remove(&id).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    const U: &str = "0a1b2c3d-1111-4222-8333-444455556666";

    #[test]
    fn uuid_check() {
        assert_eq!(as_uuid(U).as_deref(), Some(U));
        assert_eq!(
            as_uuid("0A1B2C3D-1111-4222-8333-444455556666").as_deref(),
            Some(U)
        );
        assert!(as_uuid("0a1b2c3d-1111-4222-8333-44445555666").is_none());
        assert!(as_uuid("0a1b2c3dx1111-4222-8333-444455556666").is_none());
        assert!(as_uuid("").is_none());
    }

    #[test]
    fn cmdline_forms() {
        let ids = |a: &[&str]| conversations_in_cmdline(a);
        assert_eq!(ids(&["claude", "--resume", U]), vec![U.to_string()]);
        assert_eq!(
            ids(&["/usr/bin/claude", "--session-id", U, "--name", "x"]),
            vec![U.to_string()]
        );
        assert_eq!(ids(&["claude", "-r", U]), vec![U.to_string()]);
        assert_eq!(
            ids(&["claude", &format!("--resume={U}")]),
            vec![U.to_string()]
        );
        assert_eq!(
            ids(&["bash", "-c", &format!("exec claude --resume '{U}' --x")]),
            vec![U.to_string()]
        );
        // no id, other flags, or a bare uuid are not matches
        assert!(ids(&["claude", "--resume"]).is_empty());
        assert!(ids(&["claude", "--continue"]).is_empty());
        assert!(ids(&["less", U]).is_empty());
        assert!(ids(&["claude", "--model", U]).is_empty());
    }

    #[test]
    fn finds_a_live_process_and_its_session_env() {
        let id = "feedface-0000-4000-8000-0123456789ab";
        let mut child = std::process::Command::new("sh")
            // a compound command keeps sh from exec'ing sleep (which would
            // replace the command line we look for)
            .args(["-c", "sleep 20; exit 0", "fake-claude", "--resume", id])
            .env(crate::core::launch::ENV_SESSION_ID, "as-session-x")
            .spawn()
            .unwrap();
        let mut found = Vec::new();
        for _ in 0..100 {
            found = conversation_holders(id);
            if !found.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].pid, child.id());
        assert_eq!(
            found[0].agent_swarm_session.as_deref(),
            Some("as-session-x")
        );
        assert!(conversation_holders("not-a-uuid").is_empty());
    }
}
