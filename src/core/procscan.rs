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

/// The flag that makes `--resume <uuid>` read a conversation into a new one
/// (a fork) instead of continuing it: such a process does not hold `<uuid>`.
const FORK_SESSION: &str = "--fork-session";

/// Flags whose value is a conversation the process opens: `--session-id`
/// always, `--resume`/`-r` unless the command line forks (`--fork-session`).
fn opening_flags(forks: bool) -> &'static [&'static str] {
    if forks {
        &["--session-id"]
    } else {
        &["--resume", "-r", "--session-id"]
    }
}

/// Conversation ids a command line opens: `--resume <uuid>`, `-r <uuid>`,
/// `--session-id <uuid>` (also `--flag=<uuid>`), whether given as separate
/// arguments or inside one `sh -c "..."` string. With `--fork-session` the
/// resumed conversation is only read (copied into a new one), so it does not
/// count.
pub fn conversations_in_cmdline<S: AsRef<str>>(args: &[S]) -> Vec<String> {
    let mut words: Vec<&str> = Vec::new();
    for a in args {
        words.extend(a.as_ref().split_whitespace());
    }
    let flags = opening_flags(
        words
            .iter()
            .any(|w| w.trim_matches(|c| c == '"' || c == '\'') == FORK_SESSION),
    );
    let mut out = Vec::new();
    for (i, w) in words.iter().enumerate() {
        let w = w.trim_matches(|c| c == '"' || c == '\'');
        let value = if let Some((flag, v)) = w.split_once('=') {
            (flag != "-r" && flags.contains(&flag)).then_some(v)
        } else if flags.contains(&w) {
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

/// Conversation ids a command line opens as separate arguments only
/// (`--resume <uuid>` as two argv elements, or `--resume=<uuid>`), not
/// mentioned inside a longer argument such as a `sh -c` script; with
/// `--fork-session` the resumed one does not count (see
/// [`conversations_in_cmdline`]).
pub fn conversations_as_args<S: AsRef<str>>(args: &[S]) -> Vec<String> {
    let flags = opening_flags(args.iter().any(|a| a.as_ref() == FORK_SESSION));
    let mut out = Vec::new();
    for (i, a) in args.iter().enumerate() {
        let a = a.as_ref();
        let value = if let Some((flag, v)) = a.split_once('=') {
            (flag != "-r" && flags.contains(&flag)).then_some(v)
        } else if flags.contains(&a) {
            args.get(i + 1).map(AsRef::as_ref)
        } else {
            None
        };
        if let Some(id) = value.and_then(as_uuid) {
            if !out.contains(&id) {
                out.push(id);
            }
        }
    }
    out
}

/// Fields of `/proc/<pid>/stat` after the command name: index 0 is the state
/// (field 3), 1 the parent pid (field 4), 19 the start time (field 22).
fn stat_fields(pid: u32) -> Option<Vec<String>> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = &text[text.rfind(')')? + 1..];
    Some(rest.split_whitespace().map(str::to_string).collect())
}

/// Start time of a process in clock ticks since boot (`/proc/<pid>/stat`
/// field 22): together with the pid it identifies the process.
pub fn process_start(pid: u32) -> Option<i64> {
    stat_fields(pid)?.get(19)?.parse().ok()
}

/// A running (not zombie) process's parent pid.
fn live_parent(pid: u32) -> Option<u32> {
    let f = stat_fields(pid)?;
    if f.first().is_some_and(|s| s == "Z" || s == "X") {
        return None;
    }
    f.get(1)?.parse().ok()
}

fn comm(pid: u32) -> Option<String> {
    std::fs::read_to_string(format!("/proc/{pid}/comm"))
        .ok()
        .map(|c| c.trim_end().to_string())
}

/// A tmux server or client. A tmux server keeps the argv of the client
/// that started it (`... new-session ... -- claude --resume <uuid>`) for its
/// whole life, so its command line names a conversation it does not hold.
fn is_tmux(pid: u32, argv0: &str) -> bool {
    let base = argv0.rsplit('/').next().unwrap_or(argv0);
    base.starts_with("tmux") || comm(pid).is_some_and(|c| c.starts_with("tmux"))
}

/// Whether `pid` has a child process that is still running.
fn has_live_child(pid: u32) -> bool {
    if let Ok(text) = std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children")) {
        return text
            .split_whitespace()
            .filter_map(|c| c.parse::<u32>().ok())
            .any(|c| live_parent(c) == Some(pid));
    }
    let Ok(rd) = std::fs::read_dir("/proc") else {
        return false;
    };
    rd.flatten()
        .filter_map(|e| e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()))
        .any(|c| live_parent(c) == Some(pid))
}

/// When `pid` is still the process that started at `start` (clock ticks;
/// unchecked when unknown) and runs as a child of a tmux server, that
/// server's pid. Used to tell a session whose tmux server cannot be reached
/// from here (another `TMUX_TMPDIR`, permissions) from one that ended.
pub fn alive_under_tmux(pid: u32, start: Option<i64>) -> Option<u32> {
    if pid == 0 {
        return None;
    }
    let parent = live_parent(pid)?;
    if start.is_some_and(|s| process_start(pid) != Some(s)) {
        return None;
    }
    comm(parent)
        .is_some_and(|c| c.starts_with("tmux"))
        .then_some(parent)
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
/// `/proc` (a few ms); never includes this process. tmux servers and clients
/// are never holders (their argv is a copy of the command they started); a
/// conversation only mentioned inside a longer argument (a `sh -c "claude
/// --resume <uuid>; ..."` wrapper) counts only while that process still runs
/// a child.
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
        let mut ids = conversations_in_cmdline(&args);
        if ids.is_empty() || is_tmux(pid, args.first().map_or("", String::as_str)) {
            continue;
        }
        let direct = conversations_as_args(&args);
        if ids.iter().any(|id| !direct.contains(id)) && !has_live_child(pid) {
            ids = direct;
            if ids.is_empty() {
                continue;
            }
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

    /// A fork (`--resume <uuid> --fork-session`) only reads `<uuid>` into a
    /// new conversation: it does not hold it. A `--session-id` still counts.
    #[test]
    fn a_forking_command_line_does_not_hold_what_it_resumes() {
        const N: &str = "99999999-1111-4222-8333-444455556666";
        let ids = |a: &[&str]| conversations_in_cmdline(a);
        let direct = |a: &[&str]| conversations_as_args(a);
        for argv in [
            vec!["claude", "--resume", U, "--fork-session"],
            vec!["claude", "--fork-session", "-r", U, "--settings", "x"],
            vec!["claude", &format!("--resume={U}"), "--fork-session"],
        ] {
            assert!(ids(&argv).is_empty(), "{argv:?}");
            assert!(direct(&argv).is_empty(), "{argv:?}");
        }
        let wrapped = format!("exec claude --resume '{U}' --fork-session");
        assert!(ids(&["sh", "-c", &wrapped]).is_empty());
        assert_eq!(
            ids(&["claude", "--resume", U, "--fork-session", "--session-id", N]),
            vec![N.to_string()]
        );
        assert_eq!(
            direct(&["claude", "--resume", U, "--fork-session", "--session-id", N]),
            vec![N.to_string()]
        );
        // without the flag the resumed conversation is held, as before
        assert_eq!(direct(&["claude", "--resume", U]), vec![U.to_string()]);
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
