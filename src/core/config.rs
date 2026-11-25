//! TOML configuration (`<config dir>/config.toml`).
//!
//! Every key is optional; unknown keys are rejected so typos surface as
//! errors instead of being silently ignored.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::core::error::{Error, Result};
use crate::core::model::Tool;
pub use crate::core::notify::NotifyEvent;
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
    pub notify: NotifyConfig,
    pub tui: TuiConfig,
    pub accounts: BTreeMap<String, AccountConfig>,
    pub tools: BTreeMap<String, ToolConfig>,
    /// `[keys]`: TUI action → key or list of keys (`""`/`[]` unbinds).
    /// Kept as raw values: the TUI's keymap reads them leniently (an
    /// unknown action or a bad key is reported, never fatal), see
    /// `tui::keys`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub keys: BTreeMap<String, toml::Value>,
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

/// `[notify]`: a sound and/or a desktop popup when a session finishes its
/// turn, needs input or fails (see [`crate::core::notify`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct NotifyConfig {
    /// Show a desktop notification (`notify-send`) that closes after
    /// `timeout_ms`.
    pub desktop: bool,
    /// How long the desktop notification stays up.
    pub timeout_ms: u64,
    /// Sound for a finished turn: "" (none), a name from `agent-swarm
    /// notify sounds`, or a sound file.
    pub sound: String,
    /// Sound when a session needs input or fails; unset: `sound`, "" for
    /// none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_sound: Option<String>,
    /// How loud the sounds play, in percent ([`NOTIFY_VOLUME_MIN`] to
    /// 100) on the scale of a desktop volume slider; 100 plays the files as
    /// they are. See [`crate::core::notify::volume_args`].
    pub volume: u32,
    /// Which events notify.
    pub events: Vec<NotifyEvent>,
    /// Notify for a session a terminal is attached to (you are looking at
    /// it) too.
    pub when_attached: bool,
    /// Program (and arguments) that plays a sound file, which is appended;
    /// empty: the first of pw-play, paplay, canberra-gtk-play, ffplay, mpv,
    /// aplay found in PATH.
    pub player: Vec<String>,
}

/// Quietest `[notify] volume` (no sound is `sound = ""`).
pub const NOTIFY_VOLUME_MIN: u32 = 1;

/// Shortest and longest `[notify] timeout_ms`.
pub const NOTIFY_TIMEOUT_MIN_MS: u64 = 500;
pub const NOTIFY_TIMEOUT_MAX_MS: u64 = 120_000;

impl Default for NotifyConfig {
    fn default() -> Self {
        NotifyConfig {
            desktop: false,
            timeout_ms: 5_000,
            sound: String::new(),
            input_sound: None,
            volume: 100,
            events: NotifyEvent::ALL.to_vec(),
            when_attached: false,
            player: Vec::new(),
        }
    }
}

impl NotifyConfig {
    /// The sound spec for an event (`None`: silent).
    pub fn sound_for(&self, event: NotifyEvent) -> Option<&str> {
        let s = match event {
            NotifyEvent::Done => self.sound.as_str(),
            NotifyEvent::Input | NotifyEvent::Error => {
                self.input_sound.as_deref().unwrap_or(&self.sound)
            }
        };
        let s = s.trim();
        (!s.is_empty()).then_some(s)
    }

    /// Whether `event` notifies at all (it is listed in `events` and makes
    /// a sound or shows a popup).
    pub fn wants(&self, event: NotifyEvent) -> bool {
        self.events.contains(&event) && (self.desktop || self.sound_for(event).is_some())
    }

    /// Nothing is ever notified.
    pub fn is_off(&self) -> bool {
        NotifyEvent::ALL.iter().all(|e| !self.wants(*e))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct TuiConfig {
    /// The TUI's colours: "agent-deck" (agent-deck's Tokyo Night, the
    /// default) or "terminal" (the terminal's own palette). Kept as
    /// written: a name that is no theme is reported by `doctor` and the
    /// default applies (see `tui::theme::choose`).
    pub theme: String,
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
            notify: NotifyConfig::default(),
            tui: TuiConfig::default(),
            accounts: BTreeMap::new(),
            tools: BTreeMap::new(),
            keys: BTreeMap::new(),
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

impl Default for TuiConfig {
    fn default() -> Self {
        TuiConfig {
            theme: "agent-deck".into(),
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

[notify]
# A sound and/or a desktop popup when a session finishes its turn ("done"),
# needs input (a permission prompt, a question) or fails ("error").
# `agent-swarm notify sounds` lists the sound names; `N` in the TUI picks
# them with a preview; `agent-swarm notify test` tries the settings.
desktop = false               # popup via notify-send...
timeout_ms = 5000             # ...that closes after this
sound = ""                    # "" (none), a sound name, or a sound file
# input_sound = "doorbell"    # needs input / error; unset: same as `sound`
volume = 100                  # percent, as on a volume slider (1-100)
events = ["done", "input", "error"]
when_attached = false         # also for a session you are attached to
# player = ["mpv", "--really-quiet"]   # default: pw-play, paplay, ... (first found)

[tui]
# Colours: "agent-deck" (agent-deck's Tokyo Night in 24-bit colour, on its own
# background) or "terminal" (the terminal's own palette and background).
# NO_COLOR, or a terminal without COLORTERM=truecolor, gets "terminal".
theme = "agent-deck"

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

# TUI keys (`?` in the TUI shows them and rebinds them). A key, a list of
# keys, or "" to unbind (the action's hint disappears too).
# [keys]
# restart = "ctrl+r"
# down = ["j", "down"]
# ack = ""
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
        if !(NOTIFY_TIMEOUT_MIN_MS..=NOTIFY_TIMEOUT_MAX_MS).contains(&self.notify.timeout_ms) {
            return Err(format!(
                "[notify] timeout_ms must be between {NOTIFY_TIMEOUT_MIN_MS} and {NOTIFY_TIMEOUT_MAX_MS}"
            ));
        }
        if !(NOTIFY_VOLUME_MIN..=100).contains(&self.notify.volume) {
            return Err(format!(
                "[notify] volume must be between {NOTIFY_VOLUME_MIN} and 100 (percent; \
                 no sound is sound = \"\")"
            ));
        }
        if self
            .notify
            .player
            .first()
            .is_some_and(|p| p.trim().is_empty())
        {
            return Err("[notify] player: the program must not be empty".into());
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

/// One change to the `[keys]` table: the action's name and its new value
/// (`None` removes the entry, so the default applies; an empty list writes
/// `""`, unbound).
pub type KeyEdit = (String, Option<Vec<String>>);

/// A value [`save_table`] writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TableValue {
    Bool(bool),
    Int(i64),
    Str(String),
    List(Vec<String>),
}

impl TableValue {
    fn to_toml(&self) -> toml_edit::Value {
        use toml_edit::Value;
        match self {
            TableValue::Bool(b) => Value::from(*b),
            TableValue::Int(i) => Value::from(*i),
            TableValue::Str(s) => Value::from(s.as_str()),
            TableValue::List(l) => Value::Array(l.iter().map(String::as_str).collect()),
        }
    }
}

/// One change to a table: the entry's name and its new value (`None`
/// removes the entry, so the default applies).
pub type TableEdit = (String, Option<TableValue>);

/// The `[keys]` value of a key list: `""` for none, a string for one, an
/// array for more.
fn key_list_value(list: &[String]) -> TableValue {
    match list {
        [] => TableValue::Str(String::new()),
        [one] => TableValue::Str(one.clone()),
        many => TableValue::List(many.to_vec()),
    }
}

/// Apply `edits` to the `[keys]` table of the config file and write it back
/// atomically (temp file + rename) with the file's mode kept. Everything
/// else in the file stays exactly as it was, comments and order included
/// (only the edited entries change). A missing file or table is created; a
/// symlinked config file is written through to its target. A file that no
/// longer parses is left alone (an error).
pub fn save_keys(path: &Path, edits: &[KeyEdit]) -> Result<()> {
    save_table(path, "keys", &key_edits(edits))
}

fn key_edits(edits: &[KeyEdit]) -> Vec<TableEdit> {
    edits
        .iter()
        .map(|(k, v)| (k.clone(), v.as_deref().map(key_list_value)))
        .collect()
}

/// [`save_keys`] for any top-level table (`[notify]`, ...): the same
/// guarantees.
pub fn save_table(path: &Path, table: &str, edits: &[TableEdit]) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let err = |message: String| Error::Config {
        path: path.to_path_buf(),
        message,
    };
    // Write through a symlink (dotfile managers link config.toml).
    let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let (text, mode) = match std::fs::read_to_string(&target) {
        Ok(t) => {
            let mode = std::fs::metadata(&target)
                .map(|m| m.permissions().mode() & 0o7777)
                .unwrap_or(0o600);
            (t, mode)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (String::new(), 0o600),
        Err(e) => return Err(err(e.to_string())),
    };
    let new = edit_table(&text, table, edits).map_err(err)?;
    if new == text {
        return Ok(());
    }
    util::write_atomic_mode(&target, new.as_bytes(), mode)
        .map_err(|e| Error::io(format!("writing {}", target.display()), e))
}

/// [`save_keys`] on text: the file with the edits applied.
pub fn edit_keys(text: &str, edits: &[KeyEdit]) -> std::result::Result<String, String> {
    edit_table(text, "keys", &key_edits(edits))
}

/// [`save_table`] on text: the file with the edits applied.
pub fn edit_table(
    text: &str,
    table: &str,
    edits: &[TableEdit],
) -> std::result::Result<String, String> {
    use toml_edit::{DocumentMut, Item, Table};
    let mut doc: DocumentMut = text
        .parse()
        .map_err(|e: toml_edit::TomlError| e.to_string().trim_end().to_string())?;
    if !doc.contains_key(table) {
        if edits.iter().all(|(_, v)| v.is_none()) {
            return Ok(text.to_string()); // nothing to remove
        }
        // Appended at the very end: after the last table and after the
        // comments that follow it (they stay where they were).
        let mut t = Table::new();
        t.set_position(Some(max_table_position(doc.as_table()) + 1));
        let trailing = doc.trailing().as_str().unwrap_or("").to_string();
        let mut prefix = trailing;
        if doc.as_table().is_empty() && prefix.trim().is_empty() {
            prefix.clear();
        } else if !prefix.ends_with("\n\n") {
            prefix.push('\n');
        }
        t.decor_mut().set_prefix(prefix);
        doc.set_trailing("");
        doc.insert(table, Item::Table(t));
    }
    // Where an entry that goes takes its comments (see below).
    let keys_pos = doc
        .get(table)
        .and_then(Item::as_table)
        .and_then(Table::position);
    let mut orphans = String::new();
    {
        let keys = doc
            .get_mut(table)
            .and_then(Item::as_table_like_mut)
            .ok_or_else(|| format!("[{table}] is not a table"))?;
        for (name, value) in edits {
            match value {
                None => {
                    let names: Vec<String> = keys.iter().map(|(k, _)| k.to_string()).collect();
                    let Some(i) = names.iter().position(|n| n == name) else {
                        continue;
                    };
                    // Comment lines above a removed entry are kept: they go
                    // to the next entry, or after the table.
                    let comment = keys
                        .key(name)
                        .and_then(|k| k.leaf_decor().prefix())
                        .and_then(|p| p.as_str())
                        .filter(|p| p.contains('#'))
                        .map(str::to_string);
                    keys.remove(name);
                    if let Some(c) = comment {
                        match names.get(i + 1).and_then(|n| keys.key_mut(n)) {
                            Some(mut next) => {
                                let old = next
                                    .leaf_decor()
                                    .prefix()
                                    .and_then(|p| p.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                next.leaf_decor_mut().set_prefix(format!("{c}{old}"));
                            }
                            None => orphans.push_str(&c),
                        }
                    }
                }
                Some(value) => {
                    let mut new = value.to_toml();
                    match keys.get_mut(name) {
                        Some(item) => {
                            // Keep the spacing and a trailing comment.
                            if let Some(old) = item.as_value() {
                                *new.decor_mut() = old.decor().clone();
                            }
                            *item = Item::Value(new);
                        }
                        None => {
                            keys.insert(name, Item::Value(new));
                        }
                    }
                }
            }
        }
    }
    if !orphans.is_empty() {
        // Comments of a last entry: before whatever follows the table.
        match keys_pos.and_then(|p| next_table_mut(doc.as_table_mut(), p)) {
            Some(t) => {
                let old = t.decor().prefix().and_then(|p| p.as_str()).unwrap_or("");
                let p = format!("{orphans}{old}");
                t.decor_mut().set_prefix(p);
            }
            None => {
                let old = doc.trailing().as_str().unwrap_or("").to_string();
                doc.set_trailing(format!("{orphans}{old}"));
            }
        }
    }
    Ok(doc.to_string())
}

/// The largest position of any table in `t` (0 without tables).
fn max_table_position(t: &toml_edit::Table) -> isize {
    t.iter()
        .filter_map(|(_, item)| item.as_table())
        .map(|sub| sub.position().unwrap_or(0).max(max_table_position(sub)))
        .max()
        .unwrap_or(0)
}

/// The table (at any depth) that comes first after position `pos`.
fn next_table_mut(t: &mut toml_edit::Table, pos: isize) -> Option<&mut toml_edit::Table> {
    fn best(
        t: &toml_edit::Table,
        pos: isize,
        path: &mut Vec<String>,
        out: &mut Option<(isize, Vec<String>)>,
    ) {
        for (k, item) in t.iter() {
            let Some(sub) = item.as_table() else {
                continue;
            };
            path.push(k.to_string());
            if let Some(p) = sub.position().filter(|p| *p > pos) {
                if out.as_ref().is_none_or(|(b, _)| p < *b) {
                    *out = Some((p, path.clone()));
                }
            }
            best(sub, pos, path, out);
            path.pop();
        }
    }
    let mut found = None;
    best(t, pos, &mut Vec::new(), &mut found);
    let (_, path) = found?;
    let mut cur = t;
    for k in &path {
        cur = cur.get_mut(k)?.as_table_mut()?;
    }
    Some(cur)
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
        assert_eq!(c.tui.theme, "agent-deck");
    }

    #[test]
    fn tui_theme_is_kept_as_written_and_never_rejected() {
        for name in ["terminal", "agent-deck", "neon", ""] {
            let c = Config::parse(&format!("[tui]\ntheme = \"{name}\"\n")).unwrap();
            assert_eq!(c.tui.theme, name);
        }
        // the table itself is as strict as the others
        let err = Config::parse("[tui]\nthemes = \"terminal\"\n").unwrap_err();
        assert!(err.contains("unknown field"), "{err}");
        let err = Config::parse("[tui]\ntheme = 1\n").unwrap_err();
        assert!(
            err.contains("theme") || err.contains("invalid type"),
            "{err}"
        );
    }

    #[test]
    fn template_parses() {
        let c = Config::parse(TEMPLATE).unwrap();
        assert_eq!(c.tools["claude"].command, "claude");
        assert_eq!(c.default_tool, "claude");
        assert_eq!(c.tui, TuiConfig::default());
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
    fn notify_section() {
        let c = Config::parse(
            "[notify]\ndesktop = true\ntimeout_ms = 3000\nsound = \"complete\"\n\
             input_sound = \"\"\nevents = [\"input\"]\nwhen_attached = true\n\
             player = [\"mpv\", \"--really-quiet\"]\nvolume = 40\n",
        )
        .unwrap();
        let n = &c.notify;
        assert!(n.desktop && n.when_attached);
        assert_eq!(n.volume, 40);
        assert_eq!(n.timeout_ms, 3000);
        assert_eq!(n.sound, "complete");
        assert_eq!(n.input_sound.as_deref(), Some(""));
        assert_eq!(n.events, [NotifyEvent::Input]);
        assert_eq!(n.player, ["mpv", "--really-quiet"]);
        // defaults: off, every event, 5 s
        let d = Config::parse("").unwrap().notify;
        assert!(d.is_off());
        assert_eq!(d.events, NotifyEvent::ALL);
        assert_eq!(d.timeout_ms, 5000);
        assert_eq!(d.input_sound, None);
        assert_eq!(d.volume, 100);
        for (bad, what) in [
            ("[notify]\ntimeout_ms = 10\n", "timeout_ms"),
            ("[notify]\ntimeout_ms = 999999\n", "timeout_ms"),
            ("[notify]\nevents = [\"done\", \"bogus\"]\n", "bogus"),
            ("[notify]\nplayer = [\"\"]\n", "player"),
            ("[notify]\nsound = 3\n", "sound"),
            ("[notify]\nvolume = 0\n", "volume"),
            ("[notify]\nvolume = 101\n", "volume"),
            ("[notify]\nloudness = 3\n", "loudness"),
        ] {
            let e = Config::parse(bad).unwrap_err();
            assert!(e.contains(what), "{bad}: {e}");
        }
        // an unknown sound is not a config error (doctor reports it)
        assert!(Config::parse("[notify]\nsound = \"no-such\"\n").is_ok());
    }

    #[test]
    fn notify_edits_keep_the_rest_of_the_file() {
        let text =
            "# mine\n[tmux]\nwidth = 120 # wide\n\n[notify]\n# the sound\nsound = \"bell\"\n";
        let out = edit_table(
            text,
            "notify",
            &[
                ("sound".into(), Some(TableValue::Str("complete".into()))),
                ("desktop".into(), Some(TableValue::Bool(true))),
                (
                    "events".into(),
                    Some(TableValue::List(vec!["done".into(), "input".into()])),
                ),
                ("input_sound".into(), None),
            ],
        )
        .unwrap();
        assert_eq!(
            out,
            "# mine\n[tmux]\nwidth = 120 # wide\n\n[notify]\n# the sound\nsound = \"complete\"\n\
             desktop = true\nevents = [\"done\", \"input\"]\n"
        );
        let c = Config::parse(&out).unwrap();
        assert!(c.notify.desktop);
        // a file without [notify] gets it at its end
        let out = edit_table(
            "[tmux]\nwidth = 120\n",
            "notify",
            &[("timeout_ms".into(), Some(TableValue::Int(3000)))],
        )
        .unwrap();
        assert_eq!(out, "[tmux]\nwidth = 120\n\n[notify]\ntimeout_ms = 3000\n");
        assert_eq!(Config::parse(&out).unwrap().notify.timeout_ms, 3000);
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

    fn edit(name: &str, v: Option<&[&str]>) -> KeyEdit {
        (
            name.to_string(),
            v.map(|v| v.iter().map(|s| s.to_string()).collect()),
        )
    }

    /// A user's file: comments everywhere, odd spacing, accounts, tools.
    const USER_FILE: &str = r#"# my agent-swarm config
default_tool = "shell"   # trailing comment
default_account = "work"

[tmux]
socket_name = "mine"
  history_limit=1234     # odd spacing

# accounts follow
[accounts.work]
claude_config_dir = "~/.claude-work"
env = { A = "1",  B = "two" }

[accounts.personal]
claude_config_dir = "~/.claude"

[keys]
# vim-ish
down = ["j", "down"]   # keep the arrow
restart = 'ctrl+r'
# no ack hint
ack = ""

[tools.aider]
command = "aider"
args = ["--no-auto-commits"]
# a closing comment
"#;

    #[test]
    fn keys_keeps_raw_values_and_shows_only_when_set() {
        let c = Config::parse(USER_FILE).unwrap();
        assert_eq!(c.keys.len(), 3);
        assert_eq!(c.keys["restart"].as_str(), Some("ctrl+r"));
        // lenient: values of any type parse (the TUI reports them)
        let c = Config::parse("[keys]\nnope = 5\nquit = true\n").unwrap();
        assert_eq!(c.keys.len(), 2);
        let shown = toml::to_string(&Config::default()).unwrap();
        assert!(!shown.contains("keys"), "{shown}");
    }

    #[test]
    fn editing_keys_touches_nothing_outside_the_edited_entries() {
        let out = edit_keys(
            USER_FILE,
            &[
                edit("restart", Some(&["ctrl+t"])),
                edit("down", Some(&["j", "ctrl+n", "down"])),
                edit("quit", Some(&["Q"])),
                edit("stop", Some(&[])),
            ],
        )
        .unwrap();
        let want = USER_FILE
            .replace("restart = 'ctrl+r'", "restart = \"ctrl+t\"")
            .replace(
                "down = [\"j\", \"down\"]   # keep the arrow",
                "down = [\"j\", \"ctrl+n\", \"down\"]   # keep the arrow",
            )
            .replace("ack = \"\"\n", "ack = \"\"\nquit = \"Q\"\nstop = \"\"\n");
        assert_eq!(out, want);
        let c = Config::parse(&out).unwrap();
        assert_eq!(c.keys["quit"].as_str(), Some("Q"));
        assert_eq!(c.keys["stop"].as_str(), Some(""));
        // the same edit again changes nothing
        let again = edit_keys(&out, &[edit("restart", Some(&["ctrl+t"]))]).unwrap();
        assert_eq!(again, out);
    }

    #[test]
    fn resetting_keys_removes_entries_and_keeps_their_comments() {
        let out = edit_keys(USER_FILE, &[edit("down", None), edit("ack", None)]).unwrap();
        // as if the entry lines were deleted: the comments above them stay
        let want = USER_FILE
            .replace("down = [\"j\", \"down\"]   # keep the arrow\n", "")
            .replace("ack = \"\"\n", "");
        assert_eq!(out, want);
        // removing what is not there is a no-op
        assert_eq!(
            edit_keys(USER_FILE, &[edit("quit", None)]).unwrap(),
            USER_FILE
        );
        assert_eq!(
            edit_keys("a = 1\n", &[edit("quit", None)]).unwrap(),
            "a = 1\n"
        );
        // the last entry of the last table: its comment stays at the end
        let text = "x = 1\n\n[keys]\nquit = \"Q\"\n# about stop\nstop = \"S\"\n";
        let out = edit_keys(text, &[edit("stop", None)]).unwrap();
        assert_eq!(out, "x = 1\n\n[keys]\nquit = \"Q\"\n# about stop\n");
    }

    #[test]
    fn a_file_without_keys_gains_the_table_at_its_end() {
        let base = USER_FILE.replace(
            "[keys]\n# vim-ish\ndown = [\"j\", \"down\"]   # keep the arrow\nrestart = 'ctrl+r'\n# no ack hint\nack = \"\"\n\n",
            "",
        );
        assert!(!base.contains("[keys]"));
        let out = edit_keys(&base, &[edit("stop", Some(&["ctrl+x", "X"]))]).unwrap();
        assert_eq!(
            out,
            format!("{base}\n[keys]\nstop = [\"ctrl+x\", \"X\"]\n"),
            "after everything, the closing comment included"
        );
        assert_eq!(
            Config::parse(&out).unwrap().keys["stop"],
            toml::Value::Array(vec!["ctrl+x".into(), "X".into()])
        );
        // empty and minimal files
        assert_eq!(
            edit_keys("", &[edit("quit", Some(&["Q"]))]).unwrap(),
            "[keys]\nquit = \"Q\"\n"
        );
        assert_eq!(
            edit_keys("a = 1", &[edit("quit", Some(&["Q"]))]).unwrap(),
            "a = 1\n\n[keys]\nquit = \"Q\"\n"
        );
        // the template (commented [keys] example at its end) stays valid
        let out = edit_keys(TEMPLATE, &[edit("quit", Some(&["Q"]))]).unwrap();
        assert!(out.starts_with(TEMPLATE), "{out}");
        assert_eq!(
            Config::parse(&out).unwrap().keys["quit"].as_str(),
            Some("Q")
        );
        // an inline table is edited in place
        let out = edit_keys("keys = { quit = \"Q\" }\n", &[edit("stop", Some(&["S"]))]).unwrap();
        let c = Config::parse(&out).unwrap();
        assert_eq!(c.keys["quit"].as_str(), Some("Q"));
        assert_eq!(c.keys["stop"].as_str(), Some("S"));
        // unparsable text is refused
        assert!(edit_keys("[keys\n", &[edit("quit", Some(&["Q"]))]).is_err());
    }

    #[test]
    fn save_keys_round_trips_keeps_the_mode_and_writes_through_symlinks() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        // a missing file is created (private)
        let p = dir.path().join("new/config.toml");
        save_keys(&p, &[edit("quit", Some(&["Q"]))]).unwrap();
        assert_eq!(Config::load(&p).unwrap().keys["quit"].as_str(), Some("Q"));
        let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        // an existing file keeps its mode
        let p = dir.path().join("config.toml");
        std::fs::write(&p, USER_FILE).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        save_keys(&p, &[edit("restart", Some(&["ctrl+t"]))]).unwrap();
        let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);
        let back = Config::load(&p).unwrap();
        assert_eq!(back.keys["restart"].as_str(), Some("ctrl+t"));
        assert_eq!(back.accounts.len(), 2);
        // no temp files left behind
        let names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(names.iter().all(|n| !n.contains(".tmp")), "{names:?}");
        // a symlinked config stays a symlink; its target is updated
        let target = dir.path().join("dotfiles-config.toml");
        std::fs::write(&target, "default_tool = \"shell\"\n").unwrap();
        let link = dir.path().join("link.toml");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        save_keys(&link, &[edit("quit", Some(&["Q"]))]).unwrap();
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(
            std::fs::read_to_string(&target)
                .unwrap()
                .contains("quit = \"Q\"")
        );
        // a file that does not parse is left alone
        std::fs::write(&p, "[keys\n").unwrap();
        assert!(save_keys(&p, &[edit("quit", Some(&["Q"]))]).is_err());
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "[keys\n");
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
