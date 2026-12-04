//! Domain types.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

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

/// A value read from its word (`as_str`), for the snapshot API.
fn from_word<'de, D: Deserializer<'de>, T: FromStr<Err = String>>(d: D) -> Result<T, D::Error> {
    let s = String::deserialize(d)?;
    s.parse().map_err(serde::de::Error::custom)
}

impl<'de> Deserialize<'de> for Status {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        from_word(d)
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

impl<'de> Deserialize<'de> for StatusSource {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        from_word(d)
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

impl<'de> Deserialize<'de> for Tool {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(Tool::from_stored(&String::deserialize(d)?))
    }
}

/// One managed session (a row of the `sessions` table). Read back
/// leniently (the snapshot API): unknown fields are ignored, and fields
/// that are not needed to identify a session default when missing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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
    #[serde(default)]
    pub status_updated_at: i64,
    /// Incremented on every status write; used for compare-and-set.
    #[serde(default)]
    pub status_rev: i64,
    pub tmux_session: String,
    /// Claude conversation id (`--session-id` / `--resume`).
    pub tool_session_id: Option<String>,
    /// True once the conversation has content and can be `--resume`d.
    #[serde(default)]
    pub tool_resumable: bool,
    pub parent_id: Option<String>,
    #[serde(default)]
    pub created_at: i64,
    pub last_activity_at: Option<i64>,
    pub archived_at: Option<i64>,
    /// Incremented on every start; hook commands carry it so hooks from a
    /// previous process of the same session (e.g. a late SessionEnd during
    /// restart) are ignored.
    #[serde(default)]
    pub launch_gen: i64,
    /// The session is meant to be running: set by start, cleared by an
    /// explicit stop or archive and by a clean exit (status 0). `recover`
    /// restarts sessions that have it but are not running.
    #[serde(default)]
    pub desired_running: bool,
    /// The launch generation whose end has been dealt with (recorded as a
    /// death, or stopped by the user). `launch_gen > ended_gen` means the
    /// current launch is still open: its end has not been recorded yet.
    #[serde(default)]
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
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Group {
    pub name: String,
    #[serde(default)]
    pub sort_order: i64,
    #[serde(default)]
    pub collapsed: bool,
    #[serde(default)]
    pub created_at: i64,
    /// Number of sessions in the group (filled by list queries).
    #[serde(default)]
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

    /// Every field of a session set to something other than its default.
    fn full_session_json() -> serde_json::Value {
        serde_json::json!({
            "id": "0a1b2c3d-1111-4222-8333-444455556666",
            "title": "t",
            "path": "/w",
            "group": "g",
            "tool": "aider",
            "account": "work",
            "status": "waiting",
            "status_source": "hook",
            "status_detail": "permission_prompt",
            "status_updated_at": 5,
            "status_rev": 6,
            "tmux_session": "as-0a1b2c3d",
            "tool_session_id": "c0ffee00-0000-4000-8000-000000000000",
            "tool_resumable": true,
            "parent_id": "p",
            "created_at": 7,
            "last_activity_at": 8,
            "archived_at": 9,
            "launch_gen": 10,
            "desired_running": true,
            "ended_gen": 11,
            "started_at": 12,
            "launch_boot_id": "b",
            "launch_server_start": 13,
            "launch_unit": "u.scope",
            "launch_server_unit": "s.scope",
            "launch_pane_id": "%1",
            "launch_pane_pid": 14,
            "launch_pane_start": 15,
            "fork_from": "f"
        })
    }

    /// The snapshot API reads a session back as written: every field
    /// survives the round trip, a custom tool included.
    #[test]
    fn a_session_round_trips_through_json() {
        let v = full_session_json();
        let s: Session = serde_json::from_value(v.clone()).unwrap();
        assert_eq!(s.tool, Tool::Custom("aider".into()));
        assert_eq!(s.status, Status::Waiting);
        assert_eq!(s.status_source, StatusSource::Hook);
        assert_eq!(serde_json::to_value(&s).unwrap(), v);
        let back: Session = serde_json::from_value(serde_json::to_value(&s).unwrap()).unwrap();
        assert_eq!(back, s);
    }

    /// Lenient where api.rs says so: unknown fields are ignored, every
    /// field not needed to identify a session may be missing (defaults:
    /// 0, false, none); strict on what is needed and on status words.
    #[test]
    fn a_session_is_read_leniently_but_its_status_words_strictly() {
        let mut v = full_session_json();
        v["from_a_newer_version"] = serde_json::json!({"x": 1});
        serde_json::from_value::<Session>(v).unwrap();
        let minimal = serde_json::json!({
            "id": "i", "title": "t", "path": "/w", "tool": "shell",
            "status": "idle", "status_source": "tmux", "tmux_session": "as-i"
        });
        let s: Session = serde_json::from_value(minimal.clone()).unwrap();
        assert_eq!(s.tool, Tool::Shell);
        assert_eq!((s.status_updated_at, s.status_rev, s.created_at), (0, 0, 0));
        assert_eq!((s.launch_gen, s.ended_gen), (0, 0));
        assert!(!s.tool_resumable && !s.desired_running);
        assert_eq!((s.group, s.parent_id, s.fork_from), (None, None, None));
        for key in [
            "id",
            "title",
            "path",
            "tool",
            "status",
            "status_source",
            "tmux_session",
        ] {
            let mut v = minimal.clone();
            v.as_object_mut().unwrap().remove(key);
            assert!(
                serde_json::from_value::<Session>(v).is_err(),
                "without {key}"
            );
        }
        for (key, bad) in [
            ("status", serde_json::json!("Idle")),
            ("status", serde_json::json!("paused")),
            ("status", serde_json::json!(3)),
            ("status_source", serde_json::json!("")),
            ("status_source", serde_json::json!("remote")),
            ("tool", serde_json::json!(null)),
        ] {
            let mut v = minimal.clone();
            v[key] = bad.clone();
            assert!(
                serde_json::from_value::<Session>(v).is_err(),
                "{key} = {bad}"
            );
        }
    }

    /// A group needs only its name; the rest defaults, and it round trips.
    #[test]
    fn a_group_is_read_with_only_its_name_and_round_trips() {
        let g: Group =
            serde_json::from_value(serde_json::json!({"name": "w", "extra": 1})).unwrap();
        assert_eq!(
            g,
            Group {
                name: "w".into(),
                sort_order: 0,
                collapsed: false,
                created_at: 0,
                session_count: 0
            }
        );
        let full = Group {
            name: "a/b".into(),
            sort_order: -2,
            collapsed: true,
            created_at: 3,
            session_count: 4,
        };
        let back: Group = serde_json::from_value(serde_json::to_value(&full).unwrap()).unwrap();
        assert_eq!(back, full);
        assert!(serde_json::from_value::<Group>(serde_json::json!({"sort_order": 1})).is_err());
    }
}
