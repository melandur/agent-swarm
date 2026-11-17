//! TOML configuration (`<config dir>/config.toml`).
//!
//! Every key is optional; unknown keys are rejected so typos surface as
//! errors instead of being silently ignored.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::core::error::{Error, Result};
use crate::core::model::Tool;
use crate::core::util;

/// Env var that overrides `[tmux] socket_name` (set inside managed sessions
/// so nested `agent-swarm` calls talk to the same server).
pub const ENV_SOCKET: &str = "AGENT_SWARM_SOCKET";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    /// Tool used by `add`/`launch` when `-c` is not given: "claude", "shell"
    /// or the name of a `[tools.<name>]` entry.
    pub default_tool: String,
    /// Account used for claude sessions when `--account` is not given.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_account: Option<String>,
    pub tmux: TmuxConfig,
    pub status: StatusConfig,
    pub log: LogConfig,
    pub inbox: InboxConfig,
    pub accounts: BTreeMap<String, AccountConfig>,
    pub tools: BTreeMap<String, ToolConfig>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct TmuxConfig {
    /// Name of the dedicated tmux server socket (`tmux -L <name>`).
    pub socket_name: String,
    /// tmux binary (name in PATH or absolute path).
    pub binary: String,
    pub history_limit: u32,
    /// Key (root table, no prefix) that detaches from a session.
    pub detach_key: String,
    /// Hard timeout for every tmux invocation (except attach).
    pub command_timeout_ms: u64,
    /// Initial size of new sessions.
    pub width: u16,
    pub height: u16,
    /// Delay between pasting text and pressing Enter in `send`.
    pub send_enter_delay_ms: u64,
    /// Source the user's ~/.tmux.conf (before agent-swarm's own options) when
    /// the dedicated server starts.
    pub load_user_config: bool,
    /// How the dedicated tmux server is started: in a transient systemd user
    /// scope of its own (`scope`), inheriting the caller's cgroup
    /// (`direct`), or `auto` (scope when `systemd-run --user` is usable).
    pub launch_as: LaunchAs,
    /// Ask systemd-oomd to avoid each session's pane scope
    /// (`ManagedOOMPreference=avoid`), so other processes are picked first
    /// under memory pressure. Off by default; see the README.
    pub protect_panes: bool,
}

/// `[tmux] launch_as`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LaunchAs {
    #[default]
    Auto,
    Scope,
    Direct,
}

impl LaunchAs {
    pub fn as_str(self) -> &'static str {
        match self {
            LaunchAs::Auto => "auto",
            LaunchAs::Scope => "scope",
            LaunchAs::Direct => "direct",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct StatusConfig {
    /// Interval between status passes in the TUI.
    pub interval_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct LogConfig {
    /// error | warn | info | debug | trace (overridden by AGENT_SWARM_LOG).
    pub level: String,
    /// Rotate the log file when it exceeds this size.
    pub max_size_mb: u64,
    /// Number of rotated files kept next to the active one.
    pub max_files: u32,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct InboxConfig {
    /// Type a one-line notice (`[agent-swarm from:<child id>] done ...`)
    /// into an idle parent Claude session when a child posts to its inbox.
    /// Done by the status pass (TUI, `list`, `status`), once per item.
    pub wake_parents: bool,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct AccountConfig {
    /// Exported as CLAUDE_CONFIG_DIR for claude sessions using this account
    /// (skipped when it is the default `~/.claude`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claude_config_dir: Option<String>,
    /// Extra environment for sessions using this account.
    pub env: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ToolConfig {
    /// Program to run. For `shell`, empty means `$SHELL` (or /bin/sh).
    pub command: String,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            default_tool: "claude".into(),
            default_account: None,
            tmux: TmuxConfig::default(),
            status: StatusConfig::default(),
            log: LogConfig::default(),
            inbox: InboxConfig::default(),
            accounts: BTreeMap::new(),
            tools: BTreeMap::new(),
        }
    }
}

impl Default for TmuxConfig {
    fn default() -> Self {
        TmuxConfig {
            socket_name: "agent-swarm".into(),
            binary: "tmux".into(),
            history_limit: 50_000,
            detach_key: "C-q".into(),
            command_timeout_ms: 5_000,
            width: 200,
            height: 50,
            send_enter_delay_ms: 100,
            load_user_config: true,
            launch_as: LaunchAs::Auto,
            protect_panes: false,
        }
    }
}

impl Default for StatusConfig {
    fn default() -> Self {
        StatusConfig { interval_ms: 1_000 }
    }
}

impl Default for LogConfig {
    fn default() -> Self {
        LogConfig {
            level: "info".into(),
            max_size_mb: 10,
            max_files: 1,
        }
    }
}

/// A commented starter config written by `agent-swarm config init`.
pub const TEMPLATE: &str = r#"# agent-swarm configuration. Every key is optional.

# Tool for `add`/`launch` without -c: "claude", "shell" or a [tools.<name>] entry.
default_tool = "claude"
# default_account = "personal"

[tmux]
socket_name = "agent-swarm"   # dedicated server: tmux -L agent-swarm
history_limit = 50000
detach_key = "C-q"            # detach from an attached session (no prefix)
command_timeout_ms = 5000     # every tmux call is killed after this
load_user_config = true       # source ~/.tmux.conf before our own options
# Start the tmux server in its own systemd user scope (survives the terminal
# that started it; deprioritized for systemd-oomd): auto | scope | direct
launch_as = "auto"
# Also ask systemd-oomd to avoid each session's pane scope (see README).
protect_panes = false

[status]
interval_ms = 1000

[log]
level = "info"                # or set AGENT_SWARM_LOG=debug
max_size_mb = 10
max_files = 1

[inbox]
# Type "[agent-swarm from:<child id>] done status=ok summary=..." into an idle
# parent Claude session when a child reports (done, urgent, stopped, error).
wake_parents = false

# [accounts.personal]
# claude_config_dir = "~/.claude"
# [accounts.work]
# claude_config_dir = "~/.claude-work"

[tools.claude]
command = "claude"
args = []

# [tools.shell]
# command = ""                # empty = $SHELL

# [tools.aider]
# command = "aider"
# args = ["--no-auto-commits"]
"#;

impl Config {
    /// Load the config file; a missing file yields the defaults.
    pub fn load(path: &Path) -> Result<Config> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Config::default()),
            Err(e) => {
                return Err(Error::Config {
                    path: path.to_path_buf(),
                    message: e.to_string(),
                });
            }
        };
        Config::parse(&text).map_err(|message| Error::Config {
            path: path.to_path_buf(),
            message,
        })
    }

    /// Parse and validate config text.
    pub fn parse(text: &str) -> std::result::Result<Config, String> {
        let cfg: Config = toml::from_str(text).map_err(|e| e.to_string().trim_end().to_string())?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Serialize and write atomically (temp file + rename).
    pub fn save(&self, path: &Path) -> Result<()> {
        let text = toml::to_string_pretty(self).map_err(|e| Error::Config {
            path: path.to_path_buf(),
            message: e.to_string(),
        })?;
        util::write_atomic(path, text.as_bytes())
            .map_err(|e| Error::io(format!("writing {}", path.display()), e))
    }

    /// Semantic validation beyond what serde checks.
    pub fn validate(&self) -> std::result::Result<(), String> {
        validate_socket_name(&self.tmux.socket_name)
            .map_err(|e| format!("[tmux] socket_name: {e}"))?;
        if self.tmux.binary.trim().is_empty() {
            return Err("[tmux] binary must not be empty".into());
        }
        if self.tmux.history_limit == 0 {
            return Err("[tmux] history_limit must be > 0".into());
        }
        if self.tmux.detach_key.trim().is_empty()
            || self.tmux.detach_key.contains(char::is_whitespace)
        {
            return Err("[tmux] detach_key must be a single tmux key name like \"C-q\"".into());
        }
        if self.tmux.command_timeout_ms < 100 {
            return Err("[tmux] command_timeout_ms must be >= 100".into());
        }
        if self.tmux.width < 20 || self.tmux.height < 5 {
            return Err("[tmux] width/height too small (min 20x5)".into());
        }
        if self.status.interval_ms < 100 {
            return Err("[status] interval_ms must be >= 100".into());
        }
        if crate::core::log::parse_level(&self.log.level).is_none() {
            return Err(format!(
                "[log] level: unknown level '{}' (expected error, warn, info, debug or trace)",
                self.log.level
            ));
        }
        if self.log.max_size_mb == 0 {
            return Err("[log] max_size_mb must be >= 1".into());
        }
        for (name, tool) in &self.tools {
            if name.is_empty()
                || !name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                return Err(format!(
                    "[tools.{name}]: tool names may only contain letters, digits, '-' and '_'"
                ));
            }
            if name != "shell" && tool.command.trim().is_empty() {
                return Err(format!("[tools.{name}] command must not be empty"));
            }
        }
        for (name, acc) in &self.accounts {
            if name.is_empty()
                || !name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                return Err(format!(
                    "[accounts.{name}]: account names may only contain letters, digits, '-' and '_'"
                ));
            }
            if let Some(d) = &acc.claude_config_dir {
                if d.trim().is_empty() {
                    return Err(format!(
                        "[accounts.{name}] claude_config_dir must not be empty"
                    ));
                }
            }
        }
        self.tool_by_name(&self.default_tool)
            .map_err(|e| format!("default_tool: {e}"))?;
        if let Some(a) = &self.default_account {
            if !self.accounts.contains_key(a) {
                return Err(format!("default_account: no [accounts.{a}] section"));
            }
        }
        Ok(())
    }

    /// Resolve a tool name ("claude", "shell", or a configured custom tool).
    pub fn tool_by_name(&self, name: &str) -> std::result::Result<Tool, String> {
        match name {
            "claude" => Ok(Tool::Claude),
            "shell" => Ok(Tool::Shell),
            other if self.tools.contains_key(other) => Ok(Tool::Custom(other.to_string())),
            other => Err(format!(
                "unknown tool '{other}' (expected claude, shell or a [tools.<name>] entry)"
            )),
        }
    }

    /// The command definition for a tool, falling back to built-in defaults.
    pub fn tool_config(&self, tool: &Tool) -> ToolConfig {
        let name = tool.as_str();
        if let Some(t) = self.tools.get(name) {
            return t.clone();
        }
        match tool {
            Tool::Claude => ToolConfig {
                command: "claude".into(),
                ..ToolConfig::default()
            },
            Tool::Shell | Tool::Custom(_) => ToolConfig::default(),
        }
    }

    /// Socket name after applying the `AGENT_SWARM_SOCKET` env override.
    pub fn effective_socket_name(&self) -> String {
        match std::env::var(ENV_SOCKET) {
            Ok(s) => match validate_socket_name(&s) {
                Ok(()) => s,
                Err(e) => {
                    log::warn!(
                        "${ENV_SOCKET}={s:?} is not usable ({e}); using [tmux] socket_name '{}'",
                        self.tmux.socket_name
                    );
                    self.tmux.socket_name.clone()
                }
            },
            Err(_) => self.tmux.socket_name.clone(),
        }
    }

    /// Effective log level after applying `AGENT_SWARM_LOG`.
    pub fn effective_log_level(&self) -> log::LevelFilter {
        std::env::var(crate::core::log::ENV_LOG)
            .ok()
            .and_then(|l| crate::core::log::parse_level(&l))
            .or_else(|| crate::core::log::parse_level(&self.log.level))
            .unwrap_or(log::LevelFilter::Info)
    }

    /// The expanded CLAUDE_CONFIG_DIR for an account, if it sets one.
    pub fn account_claude_dir(&self, account: &str, home: Option<&Path>) -> Option<PathBuf> {
        let acc = self.accounts.get(account)?;
        acc.claude_config_dir
            .as_deref()
            .map(|d| util::expand_tilde(d, home))
    }
}

/// Socket names become file names under the tmux socket dir; keep them
/// simple and never empty (an empty `-L` would be the default server).
pub fn validate_socket_name(s: &str) -> std::result::Result<(), String> {
    if s.is_empty() {
        return Err("must not be empty".into());
    }
    if s == "default" {
        return Err("'default' is the user's normal tmux server; pick another name".into());
    }
    if s.len() > 64 {
        return Err("too long (max 64 chars)".into());
    }
    if !s
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
    {
        return Err(format!(
            "'{s}' may only contain letters, digits, '-', '_' and '.'"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_is_default() {
        let c = Config::parse("").unwrap();
        assert_eq!(c, Config::default());
        assert_eq!(c.tmux.socket_name, "agent-swarm");
        assert_eq!(c.tmux.history_limit, 50_000);
        assert_eq!(c.status.interval_ms, 1000);
        assert_eq!(c.log.level, "info");
        assert!(!c.inbox.wake_parents);
    }

    #[test]
    fn template_parses() {
        let c = Config::parse(TEMPLATE).unwrap();
        assert_eq!(c.tools["claude"].command, "claude");
        assert_eq!(c.default_tool, "claude");
    }

    #[test]
    fn full_sketch_parses() {
        let text = r#"
default_tool = "claude"
default_account = "work"
[tmux]
socket_name = "agent-swarm"
history_limit = 50000
detach_key = "C-q"
[status]
interval_ms = 1000
[log]
level = "info"
max_size_mb = 10
[inbox]
wake_parents = true
[accounts.personal]
claude_config_dir = "~/.claude"
[accounts.work]
claude_config_dir = "~/.claude-work"
[tools.claude]
command = "claude"
args = []
[tools.aider]
command = "aider"
args = ["--x"]
"#;
        let c = Config::parse(text).unwrap();
        assert_eq!(c.accounts.len(), 2);
        assert!(c.inbox.wake_parents);
        assert_eq!(c.default_account.as_deref(), Some("work"));
        assert_eq!(
            c.account_claude_dir("work", Some(Path::new("/h"))),
            Some(PathBuf::from("/h/.claude-work"))
        );
        assert_eq!(
            c.tool_by_name("aider").unwrap(),
            Tool::Custom("aider".into())
        );
        assert_eq!(
            c.tool_config(&Tool::Custom("aider".into())).args,
            vec!["--x"]
        );
    }

    #[test]
    fn launch_as_and_protect_panes() {
        let c = Config::parse("").unwrap();
        assert_eq!(c.tmux.launch_as, LaunchAs::Auto);
        assert!(!c.tmux.protect_panes);
        let c = Config::parse("[tmux]\nlaunch_as = \"scope\"\nprotect_panes = true\n").unwrap();
        assert_eq!(c.tmux.launch_as, LaunchAs::Scope);
        assert!(c.tmux.protect_panes);
        assert_eq!(
            Config::parse("[tmux]\nlaunch_as = \"direct\"")
                .unwrap()
                .tmux
                .launch_as,
            LaunchAs::Direct
        );
        let err = Config::parse("[tmux]\nlaunch_as = \"systemd\"").unwrap_err();
        assert!(
            err.contains("launch_as") || err.contains("unknown variant"),
            "{err}"
        );
    }

    #[test]
    fn unknown_keys_rejected_with_location() {
        let err = Config::parse("[tmux]\nsocket = \"x\"\n").unwrap_err();
        assert!(err.contains("unknown field"), "{err}");
        assert!(err.contains("socket"), "{err}");
        assert!(err.contains("line 2"), "{err}");
        let err = Config::parse("bogus = 1").unwrap_err();
        assert!(err.contains("unknown field"), "{err}");
    }

    #[test]
    fn wrong_types_rejected() {
        let err = Config::parse("[tmux]\nhistory_limit = \"lots\"\n").unwrap_err();
        assert!(
            err.contains("history_limit") || err.contains("invalid type"),
            "{err}"
        );
    }

    #[test]
    fn semantic_validation() {
        assert!(
            Config::parse("[tmux]\nsocket_name = \"\"")
                .unwrap_err()
                .contains("socket_name")
        );
        assert!(Config::parse("[tmux]\nsocket_name = \"default\"").is_err());
        assert!(Config::parse("[tmux]\nsocket_name = \"a/b\"").is_err());
        assert!(
            Config::parse("[log]\nlevel = \"loud\"")
                .unwrap_err()
                .contains("level")
        );
        assert!(
            Config::parse("default_tool = \"nope\"")
                .unwrap_err()
                .contains("unknown tool")
        );
        assert!(
            Config::parse("default_account = \"x\"")
                .unwrap_err()
                .contains("default_account")
        );
        assert!(Config::parse("[tools.x]\ncommand = \"\"").is_err());
        assert!(Config::parse("[status]\ninterval_ms = 5").is_err());
        // shell may have an empty command (= $SHELL)
        assert!(Config::parse("[tools.shell]\ncommand = \"\"").is_ok());
    }

    #[test]
    fn missing_file_is_default_and_save_roundtrips() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("sub/config.toml");
        assert_eq!(Config::load(&p).unwrap(), Config::default());
        let mut c = Config::default();
        c.tmux.socket_name = "other".into();
        c.accounts.insert(
            "work".into(),
            AccountConfig {
                claude_config_dir: Some("~/.cw".into()),
                env: BTreeMap::new(),
            },
        );
        c.save(&p).unwrap();
        let back = Config::load(&p).unwrap();
        assert_eq!(back, c);
    }

    #[test]
    fn load_reports_path() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        std::fs::write(&p, "nope = true").unwrap();
        let e = Config::load(&p).unwrap_err().to_string();
        assert!(e.contains(&p.display().to_string()), "{e}");
    }
}
