//! Domain types.

use std::fmt;
use std::str::FromStr;

use serde::{Serialize, Serializer};

/// Session status. Stored lowercase in the database.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Status {
    /// Launched; waiting for the tool to report in.
    Starting,
    /// The agent is working.
    Running,
    /// The agent needs the user: a permission prompt, or it finished a turn
    /// that has not been looked at yet (cleared by [`crate::core::Context::acknowledge`]).
    Waiting,
    /// Alive, nothing to do.
    Idle,
    /// The tmux session is gone (or was stopped by the user).
    Stopped,
    /// The process died with a failure, launching failed, or the agent hit an
    /// API error.
    Error,
}

impl Status {
    pub const ALL: [Status; 6] = [
        Status::Starting,
        Status::Running,
        Status::Waiting,
        Status::Idle,
        Status::Stopped,
        Status::Error,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Status::Starting => "starting",
            Status::Running => "running",
            Status::Waiting => "waiting",
            Status::Idle => "idle",
            Status::Stopped => "stopped",
            Status::Error => "error",
        }
    }

    /// True for statuses that imply a live tmux session is expected.
    pub fn is_live(self) -> bool {
        matches!(
            self,
            Status::Starting | Status::Running | Status::Waiting | Status::Idle
        )
    }
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Status {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Status::ALL
            .iter()
            .copied()
            .find(|st| st.as_str() == s)
            .ok_or_else(|| format!("unknown status '{s}'"))
    }
}

impl Serialize for Status {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.as_str())
    }
}

/// Who set the current status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StatusSource {
    /// A Claude Code hook event.
    Hook,
    /// The status pass (tmux liveness facts).
    Tmux,
    /// An explicit user action (start/stop/ack).
    User,
    /// Internal bookkeeping (creation, launch failure).
    System,
}

impl StatusSource {
    pub fn as_str(self) -> &'static str {
        match self {
            StatusSource::Hook => "hook",
            StatusSource::Tmux => "tmux",
            StatusSource::User => "user",
            StatusSource::System => "system",
        }
    }
}

impl fmt::Display for StatusSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for StatusSource {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "hook" => Ok(StatusSource::Hook),
            "tmux" => Ok(StatusSource::Tmux),
            "user" => Ok(StatusSource::User),
            "system" => Ok(StatusSource::System),
            other => Err(format!("unknown status source '{other}'")),
        }
    }
}

impl Serialize for StatusSource {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.as_str())
    }
}

/// What runs in a session.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Tool {
    /// Claude Code; status comes from hooks.
    Claude,
    /// An interactive shell; status from the foreground command.
    Shell,
    /// A `[tools.<name>]` entry; status from pane activity.
    Custom(String),
}

impl Tool {
    pub fn as_str(&self) -> &str {
        match self {
            Tool::Claude => "claude",
            Tool::Shell => "shell",
            Tool::Custom(n) => n,
        }
    }

    /// Parse a stored tool name (no config validation).
    pub fn from_stored(s: &str) -> Tool {
        match s {
            "claude" => Tool::Claude,
            "shell" => Tool::Shell,
            other => Tool::Custom(other.to_string()),
        }
    }
}

impl fmt::Display for Tool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for Tool {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.as_str())
    }
}

/// One managed session (a row of the `sessions` table).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Session {
    pub id: String,
    pub title: String,
    pub path: String,
    pub group: Option<String>,
    pub tool: Tool,
    pub account: Option<String>,
    pub status: Status,
    pub status_source: StatusSource,
    /// Free-form detail for the status ("exited with status 1",
    /// "permission_prompt", "turn-complete", ...).
    pub status_detail: Option<String>,
    /// Milliseconds since epoch.
    pub status_updated_at: i64,
    /// Incremented on every status write; used for compare-and-set.
    pub status_rev: i64,
    pub tmux_session: String,
    /// Claude conversation id (`--session-id` / `--resume`).
    pub tool_session_id: Option<String>,
    /// True once the conversation has content and can be `--resume`d.
    pub tool_resumable: bool,
    pub parent_id: Option<String>,
    pub created_at: i64,
    pub last_activity_at: Option<i64>,
    pub archived_at: Option<i64>,
    /// Incremented on every start; hook commands carry it so hooks from a
    /// previous process of the same session (e.g. a late SessionEnd during
    /// restart) are ignored.
    pub launch_gen: i64,
    /// The session is meant to be running: set by start, cleared by an
    /// explicit stop or archive and by a clean exit (status 0). `recover`
    /// restarts sessions that have it but are not running.
    pub desired_running: bool,
    /// The launch generation whose end has been dealt with (recorded as a
    /// death, or stopped by the user). `launch_gen > ended_gen` means the
    /// current launch is still open: its end has not been recorded yet.
    pub ended_gen: i64,
    /// When the current (or last) launch started, ms.
    pub started_at: Option<i64>,
    /// Boot id of the host when the current launch started.
    pub launch_boot_id: Option<String>,
    /// tmux `start_time` (unix seconds) of the server the launch ran on.
    pub launch_server_start: Option<i64>,
    /// systemd unit (cgroup leaf) of the session's pane, e.g.
    /// `tmux-spawn-<uuid>.scope`; `""` when it has none of its own.
    pub launch_unit: Option<String>,
    /// systemd unit (cgroup leaf) the tmux server ran in.
    pub launch_server_unit: Option<String>,
    /// The launch's own pane (`%N`): text is typed here, never into another
    /// pane the user split off.
    pub launch_pane_id: Option<String>,
    /// pid of the launch's pane process.
    pub launch_pane_pid: Option<i64>,
    /// Start time of that process (clock ticks since boot; guards against
    /// pid reuse).
    pub launch_pane_start: Option<i64>,
    /// A fork that has no conversation of its own yet: the Claude
    /// conversation its next start forks (`--resume <id> --fork-session`).
    /// Cleared once a hook reports the fork's own conversation id (then
    /// stored in `tool_session_id`), so later starts resume that one.
    pub fork_from: Option<String>,
}

impl Session {
    pub fn short_id(&self) -> &str {
        crate::core::util::short_id(&self.id)
    }

    /// The current launch has started and its end is not recorded yet.
    pub fn launch_open(&self) -> bool {
        self.launch_gen > self.ended_gen
    }

    /// Why this session cannot be forked (`None`: it can). Only a Claude
    /// session whose conversation has content (can be resumed) can: a
    /// fork starts as a copy of that conversation. A fork that has not
    /// learned its own conversation id yet cannot be forked either.
    pub fn fork_refusal(&self) -> Option<String> {
        if self.tool != Tool::Claude {
            return Some(format!(
                "only Claude sessions can be forked; '{}' is a {} session",
                self.title, self.tool
            ));
        }
        if self.fork_from.is_some() {
            return Some(format!(
                "'{}' is a fork without a conversation of its own yet: start it first, or fork \
                 the session it was forked from",
                self.title
            ));
        }
        if self.tool_session_id.is_none() || !self.tool_resumable {
            return Some(format!(
                "'{}' has no Claude conversation to fork yet: start it and send it a message first",
                self.title
            ));
        }
        None
    }

    /// `<group>/<title>`, or `/<title>` for an ungrouped session: titles
    /// are unique within a group, so this names one session (see
    /// [`crate::core::manager::resolve_in`]).
    pub fn qualified_title(&self) -> String {
        format!("{}/{}", self.group.as_deref().unwrap_or(""), self.title)
    }
}

/// A session group (flat names; a `/` may be used as a visual hierarchy).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Group {
    pub name: String,
    pub sort_order: i64,
    pub collapsed: bool,
    pub created_at: i64,
    /// Number of sessions in the group (filled by list queries).
    pub session_count: i64,
}

/// A child→parent event waiting in a session's inbox.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct InboxItem {
    pub id: i64,
    /// Recipient session.
    pub session_id: String,
    /// Sender (child) session, if any.
    pub from_session_id: Option<String>,
    /// "done", "error", "stopped", ...
    pub kind: String,
    pub body: String,
    pub created_at: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_roundtrip() {
        for s in Status::ALL {
            assert_eq!(s.as_str().parse::<Status>().unwrap(), s);
        }
        assert!("nope".parse::<Status>().is_err());
        assert!(Status::Idle.is_live());
        assert!(!Status::Stopped.is_live());
        assert!(!Status::Error.is_live());
    }

    #[test]
    fn tool_roundtrip() {
        assert_eq!(Tool::from_stored("claude"), Tool::Claude);
        assert_eq!(Tool::from_stored("shell"), Tool::Shell);
        assert_eq!(Tool::from_stored("aider"), Tool::Custom("aider".into()));
        assert_eq!(Tool::Custom("x".into()).as_str(), "x");
        assert_eq!(serde_json::to_string(&Tool::Claude).unwrap(), "\"claude\"");
        assert_eq!(
            serde_json::to_string(&Status::Waiting).unwrap(),
            "\"waiting\""
        );
    }
}
