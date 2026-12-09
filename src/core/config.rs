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
    /// `[ssh]`: how other machines are reached (see [`crate::core::ssh`]).
    /// Shown (`config show`) only when it differs from the defaults, so a
    /// config without other machines looks as it always did.
    #[serde(skip_serializing_if = "SshConfig::is_default")]
    pub ssh: SshConfig,
    pub accounts: BTreeMap<String, AccountConfig>,
    pub tools: BTreeMap<String, ToolConfig>,
    /// `[hosts.<name>]`: other machines whose sessions are shown here.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub hosts: BTreeMap<String, HostConfig>,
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
    /// What this machine is called in the TUI's list while other machines
    /// are shown (default: [`LOCAL_HOST_NAME`]). Only a label: `-H` and the
    /// `host` commands know this machine by nothing but it and `local`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub machine_name: Option<String>,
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

/// `[ssh]`: the SSH client used to reach the machines of `[hosts]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct SshConfig {
    /// ssh binary (name in PATH or a path; a leading `~` is expanded).
    pub binary: String,
    /// Extra arguments, passed before the destination (e.g. `["-F",
    /// "/path/ssh_config"]`). Only the options of [`SSH_ARG_OPTIONS`] and
    /// [`SSH_ARG_FLAGS`]: other flags would override the guard.
    pub args: Vec<String>,
    /// Hard timeout of every call made without a person at a terminal.
    pub command_timeout_ms: u64,
    /// Hard timeout of opening a connection (a key touch may be pending).
    pub connect_timeout_ms: u64,
    /// A shared connection nothing uses closes after this (`ControlPersist`).
    pub idle_exit_s: u64,
    /// The TUI reaches each machine's agent-swarm through one long-lived
    /// `api serve` there instead of one ssh session per call
    /// (`core::serve`). `false`: every call by itself.
    pub channel: bool,
}

/// `[ssh] args` options that take a value (attached, `-p2222`, or the next
/// word). Together with [`SSH_ARG_FLAGS`] the whole allow list: ssh flags
/// set options directly and so override the `-o` options agent-swarm puts
/// first (`-S`, `-M`, `-O`, `-q`, `-J`, `-tt`, ...), which would undo the
/// guard or the control settings.
pub const SSH_ARG_OPTIONS: [&str; 5] = ["-F", "-o", "-i", "-p", "-l"];
/// `[ssh] args` flags without a value.
pub const SSH_ARG_FLAGS: [&str; 2] = ["-4", "-6"];

/// `-o` options refused in `[ssh] args` (compared in any letter case):
/// each changes how a call runs. `ForkAfterAuthentication` puts a client in
/// the background before its command ran, `StdinNull` drops the stdin a
/// call sends, `SessionType` can stop the command from running, and the
/// forwards would make the shared connection bind ports (and with
/// `ExitOnForwardFailure`, make a second login fail).
pub const SSH_REFUSED_OPTIONS: [&str; 6] = [
    "ForkAfterAuthentication",
    "StdinNull",
    "SessionType",
    "LocalForward",
    "RemoteForward",
    "DynamicForward",
];

/// The name of a `-o` option value written plainly: any number of spaces
/// and tabs (exactly those two; ssh skips them and reads the next word as
/// the name, so `-o User=me` as one word works), then one or more ASCII
/// letters or digits, then exactly `=`, a space or a tab. The name
/// returned is the keyword ssh reads. Any other form gives `None` and is
/// refused: ssh reads such text in ways a check here would have to copy
/// exactly (measured, OpenSSH 10.6: `"StdinNull"yes`, `Stdin"Null"yes`,
/// `=StdinNull yes`, ` =StdinNull yes`, a line break or carriage return
/// before the name and a carriage return after it all set
/// `stdinnull yes`), so it is not worked out at all. Every ssh keyword is
/// ASCII letters and digits, so no real option is lost; quotes after the
/// name are fine, and a refused name inside a value
/// (`SetEnv=StdinNull=yes`) stays a value, as ssh reads it.
///
/// This guards against a mistake in `[ssh] args`; it is not a boundary:
/// the ssh config file (the user's, or one given with `-F`) can still set
/// `StdinNull`, `SessionType` or `ForkAfterAuthentication`. agent-swarm
/// does not pin them on its calls because ssh before 8.7 does not know
/// them; forwards are cleared by `ClearAllForwardings=yes`.
fn ssh_option_name(v: &str) -> Option<&str> {
    // not trim_start(): it also drops line breaks and Unicode spaces
    let v = v.trim_start_matches([' ', '\t']);
    let end = v
        .find(|c: char| !c.is_ascii_alphanumeric())
        .unwrap_or(v.len());
    match v[end..].chars().next() {
        Some('=' | ' ' | '\t') if end > 0 => Some(&v[..end]),
        _ => None,
    }
}

/// Why `[ssh] args` cannot be used, if it cannot.
fn ssh_args_problem(args: &[String]) -> std::result::Result<(), String> {
    let refused_option = |word: &str, v: &str| {
        let Some(name) = ssh_option_name(v) else {
            return Some(Err(format!(
                "[ssh] args: {word:?} is not a plain -o option; write it as Name=value \
                 (or Name value): a name of letters and digits only, with nothing but \
                 spaces or tabs before it"
            )));
        };
        SSH_REFUSED_OPTIONS
            .iter()
            .find(|r| r.eq_ignore_ascii_case(name))
            .map(|r| {
                Err(format!(
                    "[ssh] args: {v:?} sets {r}, which changes how agent-swarm's calls run \
                     (ForkAfterAuthentication, StdinNull, SessionType and port forwards are \
                     not allowed there); remove it"
                ))
            })
    };
    let refuse = |word: &str, why: &str| {
        Err(format!(
            "[ssh] args: {word:?} {why}; only -F <file>, -o <option>, -i <file>, -p <port>, \
             -l <user>, -4 and -6 are allowed: use -o Option=value (for a jump host \
             -o ProxyJump=...) or the ssh config file"
        ))
    };
    let mut words = args.iter();
    while let Some(w) = words.next() {
        if w.contains('\0') {
            return refuse(w, "contains a NUL byte");
        }
        if SSH_ARG_FLAGS.contains(&w.as_str()) {
            continue;
        }
        if let Some(opt) = SSH_ARG_OPTIONS.iter().find(|o| w.starts_with(*o)) {
            // the word holding the value, shown in a refusal
            let (word, value) = if w.len() > opt.len() {
                (w.as_str(), &w[opt.len()..]) // the value is attached
            } else {
                match words.next() {
                    Some(v) if v.contains('\0') => return refuse(v, "contains a NUL byte"),
                    Some(v) => (v.as_str(), v.as_str()),
                    None => return refuse(w, "needs a value"),
                }
            };
            if *opt == "-o" {
                if let Some(e) = refused_option(word, value) {
                    return e;
                }
            }
            continue;
        }
        if w == "--" {
            return refuse(
                w,
                "is not allowed (agent-swarm adds the destination after `--` itself)",
            );
        }
        return refuse(w, "is not allowed");
    }
    Ok(())
}

/// Shortest `[ssh] command_timeout_ms` and `connect_timeout_ms`.
pub const SSH_TIMEOUT_MIN_MS: u64 = 500;
/// Range of `[ssh] idle_exit_s`.
pub const SSH_IDLE_EXIT_MIN_S: u64 = 2;
pub const SSH_IDLE_EXIT_MAX_S: u64 = 3600;
/// Shortest `[hosts.<name>] interval_ms`.
pub const HOST_INTERVAL_MIN_MS: u64 = 500;
/// Longest host name (it becomes a socket file name, which must stay short).
pub const HOST_NAME_MAX: usize = 32;

impl SshConfig {
    pub fn is_default(&self) -> bool {
        *self == SshConfig::default()
    }
}

impl Default for SshConfig {
    fn default() -> Self {
        SshConfig {
            binary: "ssh".into(),
            args: Vec::new(),
            command_timeout_ms: 10_000,
            connect_timeout_ms: 60_000,
            idle_exit_s: 60,
            channel: true,
        }
    }
}

/// The longest `[hosts.<name>] bin` (a path; it is part of every command
/// line sent there).
pub const HOST_BIN_MAX: usize = 4096;

/// `[hosts.<name>]`: another machine running its own agent-swarm.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct HostConfig {
    /// SSH destination: an alias from the ssh config or `user@host`
    /// (default: the host's name).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ssh: Option<String>,
    /// agent-swarm on that machine: a name on its `PATH` or a path (a
    /// leading `~/` is that machine's home).
    pub bin: String,
    /// Which of its groups are shown here. `None`: not chosen yet (nothing
    /// is fetched).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub groups: Option<HostGroups>,
    /// Whether the TUI connects when it starts.
    pub connect: ConnectMode,
    /// Poll interval while connected.
    pub interval_ms: u64,
}

impl Default for HostConfig {
    fn default() -> Self {
        HostConfig {
            ssh: None,
            bin: "agent-swarm".into(),
            groups: None,
            connect: ConnectMode::Manual,
            interval_ms: 2_000,
        }
    }
}

impl HostConfig {
    /// The SSH destination of host `name`.
    pub fn destination<'a>(&'a self, name: &'a str) -> &'a str {
        self.ssh.as_deref().unwrap_or(name)
    }
}

/// `[hosts.<name>] connect`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConnectMode {
    /// Only when asked (a key in the TUI, `host connect`).
    #[default]
    Manual,
    /// The TUI connects when it starts.
    Auto,
}

impl ConnectMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ConnectMode::Manual => "manual",
            ConnectMode::Auto => "auto",
        }
    }
}

/// `[hosts.<name>] groups` when set: the string `"all"` (every group,
/// also those created later) or a list of group names (`""` is the
/// ungrouped sessions).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostGroups {
    All,
    List(Vec<String>),
}

impl HostGroups {
    /// Whether a session in `group` (`None`: ungrouped) is shown.
    pub fn contains(&self, group: Option<&str>) -> bool {
        match self {
            HostGroups::All => true,
            HostGroups::List(l) => {
                let g = group.unwrap_or("");
                l.iter().any(|x| x == g)
            }
        }
    }
}

impl Serialize for HostGroups {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        match self {
            HostGroups::All => s.serialize_str("all"),
            HostGroups::List(l) => l.serialize(s),
        }
    }
}

impl<'de> Deserialize<'de> for HostGroups {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = HostGroups;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("\"all\" or a list of group names")
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> std::result::Result<HostGroups, E> {
                if v == "all" {
                    Ok(HostGroups::All)
                } else {
                    Err(E::custom(format!(
                        "expected \"all\" or a list of group names, found \"{v}\" \
                         (one group is [\"{v}\"])"
                    )))
                }
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<HostGroups, A::Error> {
                let mut out = Vec::new();
                while let Some(g) = seq.next_element::<String>()? {
                    out.push(g);
                }
                Ok(HostGroups::List(out))
            }
        }
        d.deserialize_any(V)
    }
}

/// The host name that stands for this machine; no `[hosts.<name>]` may
/// take it.
pub const LOCAL_HOST_NAME: &str = "local";

/// Why `name` cannot be what this machine is called (`[tui]
/// machine_name`; `None`: it can): as a `[hosts.<name>]` name, except that
/// [`LOCAL_HOST_NAME`] is its default.
pub fn machine_name_problem(name: &str) -> Option<String> {
    if name.eq_ignore_ascii_case(LOCAL_HOST_NAME) {
        return None;
    }
    host_name_problem(name).map(|p| p.replacen("host name", "machine name", 1))
}

/// Set what this machine is called (`[tui] machine_name`); [`None`] or
/// [`LOCAL_HOST_NAME`] removes the entry (the default).
pub fn set_machine_name(path: &Path, lock: &Path, name: Option<&str>) -> Result<()> {
    let value = name
        .filter(|n| *n != LOCAL_HOST_NAME)
        .map(|n| TableValue::Str(n.to_string()));
    save_table(path, lock, "tui", &[("machine_name".to_string(), value)])
}

/// Why `name` cannot be a `[hosts.<name>]` name (`None`: it can): letters,
/// digits, `-` and `_`, at most [`HOST_NAME_MAX`] characters (it names the
/// control socket file), not starting with `-`, and not
/// [`LOCAL_HOST_NAME`] in any case.
pub fn host_name_problem(name: &str) -> Option<String> {
    if name.is_empty() {
        return Some("host names must not be empty".into());
    }
    if name.eq_ignore_ascii_case(LOCAL_HOST_NAME) {
        return Some(format!(
            "host name '{name}' is reserved (it stands for this machine)"
        ));
    }
    if name.len() > HOST_NAME_MAX {
        return Some(format!(
            "host name '{name}' is too long (at most {HOST_NAME_MAX} characters)"
        ));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Some(format!(
            "host name '{name}' may only contain letters, digits, '-' and '_'"
        ));
    }
    // Given on a command line (`host connect <name>`, `-H <name>`, and in
    // every hint that prints one) it would be read as an option.
    if name.starts_with('-') {
        return Some(format!("host name '{name}' must not start with '-'"));
    }
    None
}

/// Why `dest` cannot be an SSH destination (`None`: it can). One that
/// starts with `-` would be read as an option, and whitespace or control
/// characters have no place in a host name or alias.
pub fn ssh_destination_problem(dest: &str) -> Option<String> {
    if dest.is_empty() {
        return Some("the ssh destination must not be empty".into());
    }
    if dest.starts_with('-') {
        return Some(format!(
            "the ssh destination '{dest}' must not start with '-'"
        ));
    }
    if dest.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Some(format!(
            "the ssh destination {dest:?} must not contain whitespace or control characters"
        ));
    }
    None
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
            ssh: SshConfig::default(),
            accounts: BTreeMap::new(),
            tools: BTreeMap::new(),
            hosts: BTreeMap::new(),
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
            machine_name: None,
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
# What this machine is called in the list while other machines are shown
# (`r` on its row changes it; letters, digits, - and _).
# machine_name = "local"

# How the machines of [hosts.<name>] (below) are reached (the defaults; left
# commented, so that an older agent-swarm still reads this file).
# [ssh]
# binary = "ssh"                # a leading ~ is expanded
# args = []                     # before the destination, e.g. ["-F", "/path/ssh_config"];
#                               # only -F, -o, -i, -p, -l, -4, -6 (a jump host: -o ProxyJump=...)
# command_timeout_ms = 10000    # hard timeout of every background call
# connect_timeout_ms = 60000    # opening a connection (a key touch may be pending)
# idle_exit_s = 60              # an unused shared connection closes after this (2-3600)
# channel = true                # the TUI talks to a machine through one long-lived process there;
#                               # false: one ssh session per call (slower)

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

# Other machines running their own agent-swarm, reached over SSH
# (`agent-swarm host add <name>`; then `agent-swarm -H <name> list`).
# [hosts.nugget]
# ssh = "nugget"              # destination: an ssh alias or user@host (default: the name)
# bin = "agent-swarm"         # agent-swarm there: a name on its PATH, or a path (~ allowed)
# groups = ["herald", ""]     # its groups shown here ("" = ungrouped) or "all"; unset: not chosen yet
# connect = "manual"          # manual | auto: the TUI connects when it starts
# interval_ms = 2000          # poll interval while connected (min 500)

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

    /// What this machine is called in the TUI's list (`[tui]
    /// machine_name`, else [`LOCAL_HOST_NAME`]).
    pub fn machine_name(&self) -> &str {
        self.tui.machine_name.as_deref().unwrap_or(LOCAL_HOST_NAME)
    }

    /// Why no other machine can be called `name` when this machine is
    /// (`None`: it is not). Case is ignored, as for `local`.
    pub fn this_machine_has(&self, name: &str) -> Option<String> {
        name.eq_ignore_ascii_case(self.machine_name()).then(|| {
            format!("this machine is called '{name}' ([tui] machine_name); choose another name")
        })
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
        self.validate_ssh()?;
        self.tool_by_name(&self.default_tool)
            .map_err(|e| format!("default_tool: {e}"))?;
        if let Some(a) = &self.default_account {
            if !self.accounts.contains_key(a) {
                return Err(format!("default_account: no [accounts.{a}] section"));
            }
        }
        Ok(())
    }

    /// `[ssh]` and `[hosts.<name>]`.
    fn validate_ssh(&self) -> std::result::Result<(), String> {
        let ssh = &self.ssh;
        if ssh.binary.trim().is_empty() {
            return Err("[ssh] binary must not be empty".into());
        }
        ssh_args_problem(&ssh.args)?;
        for (key, v) in [
            ("command_timeout_ms", ssh.command_timeout_ms),
            ("connect_timeout_ms", ssh.connect_timeout_ms),
        ] {
            if v < SSH_TIMEOUT_MIN_MS {
                return Err(format!("[ssh] {key} must be >= {SSH_TIMEOUT_MIN_MS}"));
            }
        }
        if !(SSH_IDLE_EXIT_MIN_S..=SSH_IDLE_EXIT_MAX_S).contains(&ssh.idle_exit_s) {
            return Err(format!(
                "[ssh] idle_exit_s must be between {SSH_IDLE_EXIT_MIN_S} and {SSH_IDLE_EXIT_MAX_S}"
            ));
        }
        if let Some(n) = &self.tui.machine_name {
            if let Some(p) = machine_name_problem(n) {
                return Err(format!("[tui] machine_name: {p}"));
            }
        }
        for (name, h) in &self.hosts {
            if let Some(p) = host_name_problem(name) {
                return Err(format!("[hosts.{name}]: {p}"));
            }
            if let Some(p) = self.this_machine_has(name) {
                return Err(format!("[hosts.{name}]: {p}"));
            }
            if let Some(p) = ssh_destination_problem(h.destination(name)) {
                return Err(format!("[hosts.{name}] ssh: {p}"));
            }
            if h.bin.trim().is_empty() {
                return Err(format!("[hosts.{name}] bin must not be empty"));
            }
            if h.bin.chars().any(char::is_control) {
                return Err(format!(
                    "[hosts.{name}] bin must not contain control characters"
                ));
            }
            // It is part of every command line sent there.
            if h.bin.len() > HOST_BIN_MAX {
                return Err(format!(
                    "[hosts.{name}] bin is too long (at most {HOST_BIN_MAX} bytes)"
                ));
            }
            // `command -v -x` (the install's lookup) reads it as an option;
            // trimmed, as the install takes it.
            if h.bin.trim_start().starts_with('-') {
                return Err(format!(
                    "[hosts.{name}] bin must not start with '-' (a file of that name can be \
                     given as ./{})",
                    h.bin.trim()
                ));
            }
            if h.interval_ms < HOST_INTERVAL_MIN_MS {
                return Err(format!(
                    "[hosts.{name}] interval_ms must be >= {HOST_INTERVAL_MIN_MS}"
                ));
            }
            if let Some(HostGroups::List(l)) = &h.groups {
                if let Some(g) = l.iter().find(|g| g.chars().any(char::is_control)) {
                    return Err(format!(
                        "[hosts.{name}] groups: {g:?} must not contain control characters"
                    ));
                }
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
/// longer parses is left alone (an error). `lock` is the lock file held
/// meanwhile (`Paths::config_lock_file`, see [`rewrite_config`]).
pub fn save_keys(path: &Path, lock: &Path, edits: &[KeyEdit]) -> Result<()> {
    save_table(path, lock, "keys", &key_edits(edits))
}

fn key_edits(edits: &[KeyEdit]) -> Vec<TableEdit> {
    edits
        .iter()
        .map(|(k, v)| (k.clone(), v.as_deref().map(key_list_value)))
        .collect()
}

/// [`save_keys`] for any top-level table (`[notify]`, ...): the same
/// guarantees.
pub fn save_table(path: &Path, lock: &Path, table: &str, edits: &[TableEdit]) -> Result<()> {
    save_table_at(path, lock, &[table], edits)
}

/// [`save_table`] for a table at any depth: `&["hosts", "nugget"]` is
/// `[hosts.nugget]`. A missing table (and its missing parents) is created.
pub fn save_table_at(path: &Path, lock: &Path, table: &[&str], edits: &[TableEdit]) -> Result<()> {
    rewrite_config(path, lock, |text| edit_table_at(text, table, edits))
}

/// How long [`rewrite_config`] waits for another writer's lock before it
/// goes on without it.
const CONFIG_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Holds the lock around a rewrite of the config file: an exclusive
/// `flock(2)` on a lock file of its own in agent-swarm's data directory
/// (`Paths::config_lock_file`), released when this is dropped or, by the
/// kernel, when the process dies. The file is opened for writing (so the
/// lock reaches the server of an NFS home, and two machines sharing it are
/// ordered too) and created 0600 in a private directory: nobody else can
/// open it and hold the writers off. It stays after use: a lock file
/// removed after use lets two writers hold "the" lock at once. Nothing is
/// created or locked next to the config: a config linked into a dotfiles
/// checkout must not gain an untracked file there, and a lock on its
/// directory could be held by anybody who can read that directory. The
/// config file itself is never locked: it is replaced by a rename, and a
/// lock on the old file would not hold off a writer that opened the new
/// one. There is one lock per data directory, whatever config file is
/// written: two processes writing one config with different data
/// directories are not ordered, two writing different configs with one
/// data directory wait for each other for a moment.
struct ConfigLock {
    _file: std::fs::File,
}

/// Take the lock file `lock`, waiting up to `wait`; its directory is
/// created (0700, as `Paths::ensure_dirs` does) when missing, since not
/// every command creates the data directory before it writes the config.
/// None, with a warning in the log, when it cannot be had: the directory
/// cannot be created, the file cannot be opened or created, it is a
/// symbolic link (never followed: one planted at its name would have a
/// file created wherever it points), or another writer holds it longer (a
/// hung process). The edit then goes on without it: a write of the config
/// never fails or hangs because of its lock.
fn lock_config(lock: &Path, wait: std::time::Duration) -> Option<ConfigLock> {
    use rustix::fs::{FlockOperation, Mode, OFlags, flock};
    use rustix::io::Errno;
    use std::os::unix::fs::DirBuilderExt;
    if let Some(dir) = lock.parent().filter(|d| !d.as_os_str().is_empty()) {
        if let Err(e) = std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
        {
            log::warn!(
                "creating {}: {e}; writing the config without its lock",
                dir.display()
            );
            return None;
        }
    }
    // Close-on-exec: a child started meanwhile does not hold the lock on.
    let fd = match rustix::fs::open(
        lock,
        OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    ) {
        Ok(fd) => fd,
        Err(e) => {
            let why = if e == Errno::LOOP {
                "it is a symbolic link, which is not followed; remove it".to_string()
            } else {
                std::io::Error::from(e).to_string()
            };
            log::warn!(
                "locking {}: {why}; writing the config without it",
                lock.display()
            );
            return None;
        }
    };
    let file = std::fs::File::from(fd);
    let deadline = std::time::Instant::now() + wait;
    loop {
        match flock(&file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => return Some(ConfigLock { _file: file }),
            Err(e) if e == Errno::WOULDBLOCK || e == Errno::INTR => {}
            Err(e) => {
                log::warn!(
                    "locking {}: {e}; writing the config without it",
                    lock.display()
                );
                return None;
            }
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            log::warn!(
                "{} is still locked after {} ms; writing the config without it",
                lock.display(),
                wait.as_millis()
            );
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(10).min(deadline - now));
    }
}

/// Read the config file (through a symlink), apply `edit` to its text and
/// write the result back atomically with the file's mode kept (a missing
/// file is created 0600). Nothing is written when the text is unchanged.
/// The whole read-edit-write holds the lock file `lock` (see
/// [`ConfigLock`]; one that cannot be had within [`CONFIG_LOCK_WAIT`] is
/// done without, with a warning): writers at the same time (two TUIs, a
/// TUI and `host groups`) are ordered, so that writers of different keys or tables keep each other's
/// changes. It does not merge one value: two writers that set the same
/// machine's `groups` replace the list whole, and the last one wins. A
/// running TUI never reads the file again, so its next save of a
/// machine's groups (`p`, groups following an action, the save at quit)
/// drops a change made meanwhile with `host groups` or in another TUI.
fn rewrite_config(
    path: &Path,
    lock: &Path,
    edit: impl FnOnce(&str) -> std::result::Result<String, String>,
) -> Result<()> {
    rewrite_config_waiting(path, lock, CONFIG_LOCK_WAIT, edit)
}

/// [`rewrite_config`] that waits up to `wait` for the lock (the tests
/// shorten or lengthen the wait).
fn rewrite_config_waiting(
    path: &Path,
    lock: &Path,
    wait: std::time::Duration,
    edit: impl FnOnce(&str) -> std::result::Result<String, String>,
) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let err = |message: String| Error::Config {
        path: path.to_path_buf(),
        message,
    };
    // Write through a symlink (dotfile managers link config.toml).
    let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let _lock = lock_config(lock, wait);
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
    let new = edit(&text).map_err(err)?;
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
    edit_table_at(text, &[table], edits)
}

fn parse_doc(text: &str) -> std::result::Result<toml_edit::DocumentMut, String> {
    text.parse()
        .map_err(|e: toml_edit::TomlError| e.to_string().trim_end().to_string())
}

/// The item at `path` (each step a table, inline or not).
fn item_at<'a>(root: &'a toml_edit::Table, path: &[&str]) -> Option<&'a toml_edit::Item> {
    let (first, rest) = path.split_first()?;
    let mut cur = root.get(first)?;
    for k in rest {
        cur = cur.as_table_like()?.get(k)?;
    }
    Some(cur)
}

fn item_at_mut<'a>(
    root: &'a mut toml_edit::Table,
    path: &[&str],
) -> Option<&'a mut toml_edit::Item> {
    let (first, rest) = path.split_first()?;
    let mut cur = root.get_mut(first)?;
    for k in rest {
        cur = cur.as_table_like_mut()?.get_mut(k)?;
    }
    Some(cur)
}

/// `hosts.nugget` for `&["hosts", "nugget"]`.
fn dotted(path: &[&str]) -> String {
    path.join(".")
}

/// [`save_table_at`] on text: the file with the edits applied.
pub fn edit_table_at(
    text: &str,
    table: &[&str],
    edits: &[TableEdit],
) -> std::result::Result<String, String> {
    use toml_edit::{Item, Table};
    let name = dotted(table);
    let Some((last, parents)) = table.split_last() else {
        return Err("no table named".into());
    };
    let mut doc = parse_doc(text)?;
    if item_at(doc.as_table(), table).is_none() {
        if edits.iter().all(|(_, v)| v.is_none()) {
            return Ok(text.to_string()); // nothing to remove
        }
        // Appended at the very end: after the last table and after the
        // comments that follow it (they stay where they were). Missing
        // parents are implicit (no header of their own: `[hosts.nugget]`).
        let mut t = Table::new();
        t.set_position(Some(max_table_position(doc.as_table()) + 1));
        let trailing = doc.trailing().as_str().unwrap_or("").to_string();
        let mut prefix = trailing.clone();
        if doc.as_table().is_empty() && prefix.trim().is_empty() {
            prefix.clear();
        } else if !prefix.ends_with("\n\n") {
            prefix.push('\n');
        }
        t.decor_mut().set_prefix(prefix);
        doc.set_trailing("");
        let mut parent: &mut dyn toml_edit::TableLike = doc.as_table_mut();
        for p in parents {
            if parent.get(p).is_none() {
                let mut implicit = Table::new();
                implicit.set_implicit(true);
                parent.insert(p, Item::Table(implicit));
            }
            parent = parent
                .get_mut(p)
                .and_then(Item::as_table_like_mut)
                .ok_or_else(|| format!("[{}] is not a table", dotted(&table[..=0])))?;
        }
        parent.insert(last, Item::Table(t));
        // In an inline parent (`hosts = { b = {} }`) it became an inline
        // table, which drops the decor: the file's closing text stays
        // where it was.
        if item_at(doc.as_table(), table)
            .and_then(Item::as_table)
            .is_none()
        {
            doc.set_trailing(trailing);
        }
    }
    // Where an entry that goes takes its comments (see below).
    let keys_pos = item_at(doc.as_table(), table)
        .and_then(Item::as_table)
        .and_then(Table::position);
    // A table written with dotted keys (`nugget.ssh = ...` under
    // `[hosts]`) has its lines among those of the table with the header:
    // a comment of its last entry goes to the next of those lines.
    let header = header_depth(doc.as_table(), table);
    let header_lines = if header < table.len() {
        header_table(doc.as_table(), &table[..header])
            .map(line_paths)
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let header_pos = table_position(doc.as_table(), &table[..header]);
    let mut line_orphans: Vec<(Vec<String>, String)> = Vec::new();
    let mut orphans = String::new();
    {
        let keys = item_at_mut(doc.as_table_mut(), table)
            .and_then(Item::as_table_like_mut)
            .ok_or_else(|| format!("[{name}] is not a table"))?;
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
                            None if !header_lines.is_empty() => {
                                let mut line: Vec<String> =
                                    table[header..].iter().map(|s| s.to_string()).collect();
                                line.push(name.clone());
                                line_orphans.push((line, c));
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
    // A table written with dotted keys (`nugget.groups = ...` under
    // `[hosts]`) that lost its last key would print as nothing and so
    // vanish: it gets a header of its own (`[hosts.nugget]`).
    let vanishing = item_at(doc.as_table(), table)
        .and_then(Item::as_table)
        .is_some_and(|t| t.is_empty() && t.is_dotted());
    if vanishing {
        let mut cur = doc.as_table_mut();
        for (i, k) in table.iter().enumerate() {
            let Some(t) = cur.get_mut(k).and_then(Item::as_table_mut) else {
                break;
            };
            if t.is_dotted() {
                t.set_dotted(false);
                t.set_implicit(true);
            }
            if i + 1 == table.len() {
                t.set_implicit(false);
            }
            cur = t;
        }
    }
    for (line, c) in line_orphans {
        let moved = header_table_mut(doc.as_table_mut(), &table[..header])
            .is_some_and(|t| prepend_to_next_line(t, &header_lines, &[line], &c));
        if !moved {
            orphans.push_str(&c);
        }
    }
    if !orphans.is_empty() {
        // Comments of a last entry: before whatever follows the table.
        match keys_pos
            .or(header_pos)
            .and_then(|p| next_table_mut(doc.as_table_mut(), p))
        {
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

/// Remove the table at `path` (`&["hosts", "nugget"]`) from config text,
/// with everything in it. Comment lines above its header are kept: they
/// go before whatever follows it. A parent left empty that had no header
/// of its own (`hosts` of `[hosts.nugget]`) goes too. Returns the text
/// unchanged when there is no such table.
pub fn remove_table_at(text: &str, table: &[&str]) -> std::result::Result<String, String> {
    use toml_edit::Item;
    let Some((last, parents)) = table.split_last() else {
        return Err("no table named".into());
    };
    let mut doc = parse_doc(text)?;
    let Some(item) = item_at(doc.as_table(), table) else {
        return Ok(text.to_string());
    };
    if !item.as_table().is_some_and(|t| !t.is_dotted()) {
        return remove_lines_at(doc, table);
    }
    let (pos, comment) = match item.as_table() {
        Some(t) => (
            t.position(),
            t.decor()
                .prefix()
                .and_then(|p| p.as_str())
                .filter(|p| p.contains('#'))
                .map(str::to_string),
        ),
        None => (None, None),
    };
    let parent: &mut dyn toml_edit::TableLike = if parents.is_empty() {
        doc.as_table_mut()
    } else {
        item_at_mut(doc.as_table_mut(), parents)
            .and_then(Item::as_table_like_mut)
            .ok_or_else(|| format!("[{}] is not a table", dotted(parents)))?
    };
    parent.remove(last);
    if let Some((plast, pparents)) = parents.split_last() {
        let empty_implicit = item_at(doc.as_table(), parents)
            .and_then(Item::as_table)
            .is_some_and(|t| t.is_implicit() && t.is_empty());
        if empty_implicit {
            let grand: Option<&mut dyn toml_edit::TableLike> = if pparents.is_empty() {
                Some(doc.as_table_mut())
            } else {
                item_at_mut(doc.as_table_mut(), pparents).and_then(Item::as_table_like_mut)
            };
            if let Some(g) = grand {
                g.remove(plast);
            }
        }
    }
    if let Some(c) = comment {
        // Blank lines around the comment are not doubled: one separates it
        // from what comes before, none from what follows it.
        let body = format!("{}\n", c.trim_matches('\n'));
        match pos.and_then(|p| next_table_mut(doc.as_table_mut(), p)) {
            Some(t) => {
                let old = t.decor().prefix().and_then(|p| p.as_str()).unwrap_or("");
                let p = format!("\n{body}{}", old.trim_start_matches('\n'));
                t.decor_mut().set_prefix(p);
            }
            None => {
                // At the end of the file: as it was (a table appended by
                // `edit_table_at` took the file's closing comments).
                let lead = if c.starts_with('\n') { "\n" } else { "" };
                let old = doc.trailing().as_str().unwrap_or("").to_string();
                doc.set_trailing(format!("{old}{lead}{body}"));
            }
        }
    }
    Ok(doc.to_string())
}

/// Remove a table written without a header of its own (dotted keys,
/// `nugget.bin = ...` under `[hosts]`, or an inline table) from `doc`. The
/// comments of its lines go to the next line of the table with the header
/// (or, when it has none after them, before the next table).
fn remove_lines_at(
    mut doc: toml_edit::DocumentMut,
    table: &[&str],
) -> std::result::Result<String, String> {
    use toml_edit::Item;
    let Some((last, parents)) = table.split_last() else {
        return Err("no table named".into());
    };
    let header = header_depth(doc.as_table(), table);
    let rel: Vec<String> = table[header..].iter().map(|s| s.to_string()).collect();
    let lines = header_table(doc.as_table(), &table[..header])
        .map(line_paths)
        .unwrap_or_default();
    let header_pos = table_position(doc.as_table(), &table[..header]);
    let removed: Vec<Vec<String>> = lines
        .iter()
        .filter(|l| l.starts_with(&rel))
        .cloned()
        .collect();
    let comments: String = header_table(doc.as_table(), &table[..header])
        .map(|t| {
            removed
                .iter()
                .filter_map(|l| line_prefix(t, l))
                .filter(|p| p.contains('#'))
                .collect()
        })
        .unwrap_or_default();
    let parent: &mut dyn toml_edit::TableLike = if parents.is_empty() {
        doc.as_table_mut()
    } else {
        item_at_mut(doc.as_table_mut(), parents)
            .and_then(Item::as_table_like_mut)
            .ok_or_else(|| format!("[{}] is not a table", dotted(parents)))?
    };
    parent.remove(last);
    // A dotted parent left empty (`hosts.nugget.bin = ...` at the top) goes
    // too: it would print as nothing anyway.
    if let Some((plast, pparents)) = parents.split_last() {
        let empty_dotted = item_at(doc.as_table(), parents)
            .and_then(Item::as_table_like)
            .is_some_and(|t| t.is_dotted() && t.is_empty());
        if empty_dotted && parents.len() > header {
            let grand: Option<&mut dyn toml_edit::TableLike> = if pparents.is_empty() {
                Some(doc.as_table_mut())
            } else {
                item_at_mut(doc.as_table_mut(), pparents).and_then(Item::as_table_like_mut)
            };
            if let Some(g) = grand {
                g.remove(plast);
            }
        }
    }
    if !comments.is_empty() {
        let moved = header_table_mut(doc.as_table_mut(), &table[..header])
            .is_some_and(|t| prepend_to_next_line(t, &lines, &removed, &comments));
        if !moved {
            match header_pos.and_then(|p| next_table_mut(doc.as_table_mut(), p)) {
                Some(t) => {
                    let old = t.decor().prefix().and_then(|p| p.as_str()).unwrap_or("");
                    let p = format!("{comments}{old}");
                    t.decor_mut().set_prefix(p);
                }
                None => {
                    let old = doc.trailing().as_str().unwrap_or("").to_string();
                    let sep = if old.is_empty() || old.ends_with('\n') {
                        ""
                    } else {
                        "\n"
                    };
                    doc.set_trailing(format!("{old}{sep}{comments}"));
                }
            }
        }
    }
    Ok(doc.to_string())
}

/// How many steps of `path` lead to the table whose header prints its
/// lines: the longest prefix that is a table with a header (`[hosts]`,
/// also an implicit one), 0 for the top of the file.
fn header_depth(root: &toml_edit::Table, path: &[&str]) -> usize {
    use toml_edit::Item;
    let mut depth = 0;
    let mut cur: &dyn toml_edit::TableLike = root;
    for (i, k) in path.iter().enumerate() {
        let Some(item) = cur.get(k) else {
            break;
        };
        if let Item::Table(t) = item {
            if !t.is_dotted() {
                depth = i + 1;
            }
        }
        match item.as_table_like() {
            Some(t) => cur = t,
            None => break,
        }
    }
    depth
}

/// The table at `path` (the top of the file for an empty path).
fn header_table<'a>(
    root: &'a toml_edit::Table,
    path: &[&str],
) -> Option<&'a dyn toml_edit::TableLike> {
    if path.is_empty() {
        return Some(root);
    }
    item_at(root, path).and_then(toml_edit::Item::as_table_like)
}

fn header_table_mut<'a>(
    root: &'a mut toml_edit::Table,
    path: &[&str],
) -> Option<&'a mut dyn toml_edit::TableLike> {
    if path.is_empty() {
        return Some(root);
    }
    item_at_mut(root, path).and_then(toml_edit::Item::as_table_like_mut)
}

/// The key paths of the lines a table with a header prints, in order (a
/// dotted line `nugget.bin = ...` is `["nugget", "bin"]`).
fn line_paths(t: &dyn toml_edit::TableLike) -> Vec<Vec<String>> {
    t.get_values()
        .into_iter()
        .map(|(path, _)| path.iter().map(|k| k.get().to_string()).collect())
        .collect()
}

/// The text before the line `path` of `t` (its comments).
fn line_prefix(t: &dyn toml_edit::TableLike, path: &[String]) -> Option<String> {
    let (last, parents) = path.split_last()?;
    let mut cur = t;
    for k in parents {
        cur = cur.get(k)?.as_table_like()?;
    }
    cur.key(last)?
        .leaf_decor()
        .prefix()
        .and_then(|p| p.as_str())
        .map(str::to_string)
}

/// Put `text` before the first line of `lines` (as they were before an
/// edit) that comes after the last of `gone` and is still there. Returns
/// whether there was one.
fn prepend_to_next_line(
    t: &mut dyn toml_edit::TableLike,
    lines: &[Vec<String>],
    gone: &[Vec<String>],
    text: &str,
) -> bool {
    let Some(after) = lines.iter().rposition(|l| gone.contains(l)) else {
        return false;
    };
    lines[after + 1..]
        .iter()
        .filter(|l| !gone.contains(l))
        .find(|l| line_prefix_slot(&*t, l))
        .and_then(|l| prepend_at(t, l, text))
        .is_some()
}

/// Whether `t` has the line `path`.
fn line_prefix_slot(t: &dyn toml_edit::TableLike, path: &[String]) -> bool {
    let Some((last, parents)) = path.split_last() else {
        return false;
    };
    let mut cur = t;
    for k in parents {
        match cur.get(k).and_then(toml_edit::Item::as_table_like) {
            Some(next) => cur = next,
            None => return false,
        }
    }
    cur.key(last).is_some()
}

/// Put `text` before the line `path` of `t`.
fn prepend_at(t: &mut dyn toml_edit::TableLike, path: &[String], text: &str) -> Option<()> {
    let (last, parents) = path.split_last()?;
    let mut cur = t;
    for k in parents {
        cur = cur.get_mut(k)?.as_table_like_mut()?;
    }
    let mut key = cur.key_mut(last)?;
    let old = key
        .leaf_decor()
        .prefix()
        .and_then(|p| p.as_str())
        .unwrap_or("")
        .to_string();
    key.leaf_decor_mut().set_prefix(format!("{text}{old}"));
    Some(())
}

/// The position of the table at `path` (the top of the file for an empty
/// path).
fn table_position(root: &toml_edit::Table, path: &[&str]) -> Option<isize> {
    if path.is_empty() {
        return root.position();
    }
    item_at(root, path)
        .and_then(toml_edit::Item::as_table)
        .and_then(toml_edit::Table::position)
}

/// `[hosts.<name>]` as table edits: every key of `host` that differs from
/// the default is written, the others are removed (so the defaults apply).
pub fn host_edits(host: &HostConfig) -> Vec<TableEdit> {
    let d = HostConfig::default();
    let set = |k: &str, v: Option<TableValue>| (k.to_string(), v);
    let int = |v: u64| TableValue::Int(i64::try_from(v).unwrap_or(i64::MAX));
    vec![
        set("ssh", host.ssh.clone().map(TableValue::Str)),
        set(
            "bin",
            (host.bin != d.bin).then(|| TableValue::Str(host.bin.clone())),
        ),
        set("groups", host.groups.as_ref().map(groups_value)),
        set(
            "connect",
            (host.connect != d.connect).then(|| TableValue::Str(host.connect.as_str().into())),
        ),
        set(
            "interval_ms",
            (host.interval_ms != d.interval_ms).then(|| int(host.interval_ms)),
        ),
    ]
}

/// The config value of `groups`.
fn groups_value(g: &HostGroups) -> TableValue {
    match g {
        HostGroups::All => TableValue::Str("all".into()),
        HostGroups::List(l) => TableValue::List(l.clone()),
    }
}

/// The edited text must still be a valid config: an edit never leaves a
/// file agent-swarm refuses to start with.
fn still_valid(text: String) -> std::result::Result<String, String> {
    Config::parse(&text).map_err(|e| format!("the change would make the config invalid: {e}"))?;
    Ok(text)
}

/// Add `[hosts.<name>]` to the config file (created if missing). Refused
/// when the name is taken or the entry is not valid. Everything else in
/// the file stays as it was (see [`save_keys`]).
pub fn add_host(path: &Path, lock: &Path, name: &str, host: &HostConfig) -> Result<()> {
    rewrite_config(path, lock, |text| add_host_text(text, name, host))
}

/// [`add_host`] on text.
pub fn add_host_text(
    text: &str,
    name: &str,
    host: &HostConfig,
) -> std::result::Result<String, String> {
    if let Some(p) = host_name_problem(name) {
        return Err(p);
    }
    let cfg = Config::parse(text)?;
    if cfg.hosts.contains_key(name) {
        return Err(format!("there is already a host named '{name}'"));
    }
    let mut host = host.clone();
    host.groups = host.groups.as_ref().map(normalize_host_groups);
    let mut edits = host_edits(&host);
    if edits.iter().all(|(_, v)| v.is_none()) {
        // Only defaults: `bin` is written so the entry exists.
        edits = vec![("bin".into(), Some(TableValue::Str(host.bin.clone())))];
    }
    let edited = edit_table_at(text, &["hosts", name], &edits)?;
    still_valid(edited)
}

/// Remove `[hosts.<name>]` from the config file. Returns whether it was
/// there.
pub fn remove_host(path: &Path, lock: &Path, name: &str) -> Result<bool> {
    let mut found = false;
    rewrite_config(path, lock, |text| {
        let cfg = Config::parse(text)?;
        found = cfg.hosts.contains_key(name);
        if !found {
            return Ok(text.to_string());
        }
        remove_table_at(text, &["hosts", name])
    })?;
    Ok(found)
}

/// Rename `[hosts.<old>]` to `[hosts.<new>]` in the config file: the
/// entry keeps its keys, its comments and its place in the file. Refused
/// when there is no `old`, when `new` is taken, and for a `new` that is no
/// valid name ([`host_name_problem`]).
pub fn rename_host(path: &Path, lock: &Path, old: &str, new: &str) -> Result<()> {
    rewrite_config(path, lock, |text| rename_host_text(text, old, new))
}

/// [`rename_host`] on text.
pub fn rename_host_text(text: &str, old: &str, new: &str) -> std::result::Result<String, String> {
    use toml_edit::Item;
    if let Some(p) = host_name_problem(new) {
        return Err(p);
    }
    let cfg = Config::parse(text)?;
    if !cfg.hosts.contains_key(old) {
        return Err(format!("no host named '{old}' ([hosts.{old}])"));
    }
    if cfg.hosts.contains_key(new) {
        return Err(format!("there is already a host named '{new}'"));
    }
    let mut doc = parse_doc(text)?;
    let hosts = doc
        .as_table_mut()
        .get_mut("hosts")
        .and_then(Item::as_table_like_mut)
        .ok_or_else(|| "[hosts] is not a table".to_string())?;
    // Every entry is taken out and put back in its order, that one under
    // its new name: one written without a header of its own (an inline
    // table, dotted keys) keeps its line among the others, one with a
    // header its place in the file (its position goes with it), and each
    // its comments (in its own decor and in its key's).
    let names: Vec<String> = hosts.iter().map(|(k, _)| k.to_string()).collect();
    let mut entries = Vec::with_capacity(names.len());
    for name in names {
        let key = hosts.key(&name).cloned();
        if let Some(item) = hosts.remove(&name) {
            entries.push((name, key, item));
        }
    }
    for (name, key, item) in entries {
        let name = if name == old { new.to_string() } else { name };
        hosts.insert(&name, item);
        if let (Some(key), Some(mut k)) = (key, hosts.key_mut(&name)) {
            *k.leaf_decor_mut() = key.leaf_decor().clone();
            *k.dotted_decor_mut() = key.dotted_decor().clone();
        }
    }
    still_valid(doc.to_string())
}

/// Set `[hosts.<name>] groups` (`None` removes the key: not chosen yet).
/// The host must exist. Group names are trimmed and duplicates dropped,
/// first one kept.
pub fn set_host_groups(
    path: &Path,
    lock: &Path,
    name: &str,
    groups: Option<&HostGroups>,
) -> Result<()> {
    rewrite_config(path, lock, |text| set_host_groups_text(text, name, groups))
}

/// [`set_host_groups`] on text.
pub fn set_host_groups_text(
    text: &str,
    name: &str,
    groups: Option<&HostGroups>,
) -> std::result::Result<String, String> {
    let cfg = Config::parse(text)?;
    if !cfg.hosts.contains_key(name) {
        return Err(format!("no host named '{name}' ([hosts.{name}])"));
    }
    let groups = groups.map(normalize_host_groups);
    let edits = [("groups".to_string(), groups.as_ref().map(groups_value))];
    still_valid(edit_table_at(text, &["hosts", name], &edits)?)
}

/// Set `[hosts.<name>] bin` (`host install`, when that machine's shell
/// does not find a bare name). The host must exist and the value must be
/// valid (not empty, no control characters). Everything else in the file
/// stays as it was (see [`save_keys`]).
pub fn set_host_bin(path: &Path, lock: &Path, name: &str, bin: &str) -> Result<()> {
    rewrite_config(path, lock, |text| set_host_bin_text(text, name, bin))
}

/// [`set_host_bin`] on text.
pub fn set_host_bin_text(text: &str, name: &str, bin: &str) -> std::result::Result<String, String> {
    let cfg = Config::parse(text)?;
    if !cfg.hosts.contains_key(name) {
        return Err(format!("no host named '{name}' ([hosts.{name}])"));
    }
    let edits = [(
        "bin".to_string(),
        Some(TableValue::Str(bin.trim().to_string())),
    )];
    still_valid(edit_table_at(text, &["hosts", name], &edits)?)
}

/// Set `[hosts.<name>] connect` (the default, `manual`, removes the key).
/// The host must exist: a lone `connect` would make an entry of the name
/// alone.
pub fn set_host_connect(path: &Path, lock: &Path, name: &str, mode: ConnectMode) -> Result<()> {
    rewrite_config(path, lock, |text| set_host_connect_text(text, name, mode))
}

/// [`set_host_connect`] on text.
pub fn set_host_connect_text(
    text: &str,
    name: &str,
    mode: ConnectMode,
) -> std::result::Result<String, String> {
    let cfg = Config::parse(text)?;
    if !cfg.hosts.contains_key(name) {
        return Err(format!("no host named '{name}' ([hosts.{name}])"));
    }
    let value = (mode != ConnectMode::default()).then(|| TableValue::Str(mode.as_str().into()));
    still_valid(edit_table_at(
        text,
        &["hosts", name],
        &[("connect".to_string(), value)],
    )?)
}

/// Group names trimmed, duplicates dropped (first kept).
pub fn normalize_host_groups(g: &HostGroups) -> HostGroups {
    match g {
        HostGroups::All => HostGroups::All,
        HostGroups::List(l) => {
            let mut out: Vec<String> = Vec::with_capacity(l.len());
            for x in l {
                let x = x.trim().to_string();
                if !out.contains(&x) {
                    out.push(x);
                }
            }
            HostGroups::List(out)
        }
    }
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
        let data = tempfile::tempdir().unwrap();
        let lock = data.path().join("config.lock");
        // a missing file is created (private)
        let p = dir.path().join("new/config.toml");
        save_keys(&p, &lock, &[edit("quit", Some(&["Q"]))]).unwrap();
        assert_eq!(Config::load(&p).unwrap().keys["quit"].as_str(), Some("Q"));
        let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        // an existing file keeps its mode
        let p = dir.path().join("config.toml");
        std::fs::write(&p, USER_FILE).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        save_keys(&p, &lock, &[edit("restart", Some(&["ctrl+t"]))]).unwrap();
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
        save_keys(&link, &lock, &[edit("quit", Some(&["Q"]))]).unwrap();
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
        assert!(save_keys(&p, &lock, &[edit("quit", Some(&["Q"]))]).is_err());
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "[keys\n");
    }

    #[test]
    fn this_machines_name_is_checked_and_no_host_may_take_it() {
        let cfg = |text: &str| {
            let c: Config = toml::from_str(text).unwrap();
            c.validate().map(|()| c)
        };
        assert_eq!(cfg("").unwrap().machine_name(), "local");
        let c = cfg("[tui]\nmachine_name = \"laptop\"\n\n[hosts.nugget]\n").unwrap();
        assert_eq!(c.machine_name(), "laptop");
        assert!(c.this_machine_has("Laptop").is_some());
        assert!(c.this_machine_has("nugget").is_none());
        assert!(
            cfg("[tui]\nmachine_name = \"two words\"\n")
                .unwrap_err()
                .contains("[tui] machine_name: machine name")
        );
        assert!(
            cfg("[tui]\nmachine_name = \"laptop\"\n\n[hosts.LAPTOP]\n")
                .unwrap_err()
                .contains("this machine is called")
        );
        assert_eq!(machine_name_problem("Local"), None);
        assert!(machine_name_problem("").is_some());
        // written and removed with the rest of the file kept
        let dir = tempfile::tempdir().unwrap();
        let (p, lock) = (dir.path().join("config.toml"), dir.path().join("lock"));
        std::fs::write(&p, "# mine\n[tui]\ntheme = \"terminal\"\n").unwrap();
        set_machine_name(&p, &lock, Some("laptop")).unwrap();
        assert_eq!(Config::load(&p).unwrap().machine_name(), "laptop");
        set_machine_name(&p, &lock, Some("local")).unwrap();
        assert_eq!(
            std::fs::read_to_string(&p).unwrap(),
            "# mine\n[tui]\ntheme = \"terminal\"\n"
        );
    }

    #[test]
    fn load_reports_path() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        std::fs::write(&p, "nope = true").unwrap();
        let e = Config::load(&p).unwrap_err().to_string();
        assert!(e.contains(&p.display().to_string()), "{e}");
    }

    #[test]
    fn ssh_and_hosts_defaults_and_full_form() {
        let c = Config::parse("").unwrap();
        assert_eq!(c.ssh, SshConfig::default());
        assert_eq!(c.ssh.binary, "ssh");
        assert_eq!(c.ssh.idle_exit_s, 60);
        assert!(c.ssh.channel);
        assert!(!Config::parse("[ssh]\nchannel = false").unwrap().ssh.channel);
        assert!(c.hosts.is_empty());
        let c = Config::parse(
            r#"
[ssh]
binary = "~/bin/ssh"
args = ["-F", "/x/ssh_config"]
command_timeout_ms = 500
connect_timeout_ms = 90000
idle_exit_s = 2
[hosts.nugget]
ssh = "me@nugget.lan"
bin = "~/.local/bin/agent-swarm"
groups = ["herald", ""]
connect = "auto"
interval_ms = 500
[hosts.lab-pc_2]
"#,
        )
        .unwrap();
        assert_eq!(c.ssh.args, vec!["-F", "/x/ssh_config"]);
        let n = &c.hosts["nugget"];
        assert_eq!(n.destination("nugget"), "me@nugget.lan");
        assert_eq!(n.connect, ConnectMode::Auto);
        assert_eq!(
            n.groups,
            Some(HostGroups::List(vec!["herald".into(), String::new()]))
        );
        let f = &c.hosts["lab-pc_2"];
        assert_eq!(f, &HostConfig::default());
        assert_eq!(f.destination("lab-pc_2"), "lab-pc_2");
        assert_eq!(f.bin, "agent-swarm");
        assert_eq!(f.interval_ms, 2000);
    }

    #[test]
    fn host_groups_three_states() {
        let g = |v: &str| {
            Config::parse(&format!("[hosts.h]\n{v}\n")).map(|c| c.hosts["h"].groups.clone())
        };
        assert_eq!(g("").unwrap(), None);
        assert_eq!(g("groups = \"all\"").unwrap(), Some(HostGroups::All));
        assert_eq!(g("groups = []").unwrap(), Some(HostGroups::List(vec![])));
        assert_eq!(
            g("groups = [\"a\", \"\"]").unwrap(),
            Some(HostGroups::List(vec!["a".into(), String::new()]))
        );
        let e = g("groups = \"herald\"").unwrap_err();
        assert!(e.contains("expected \"all\" or a list"), "{e}");
        assert!(g("groups = 3").is_err());
        assert!(g("groups = [1]").is_err());
        assert!(g("groups = \"a\\u0007\"").is_err());
        assert!(g("groups = [\"a\\nb\"]").is_err());
        // contains
        let all = HostGroups::All;
        assert!(all.contains(None) && all.contains(Some("x")));
        let l = HostGroups::List(vec!["a".into(), String::new()]);
        assert!(l.contains(None) && l.contains(Some("a")) && !l.contains(Some("b")));
        let l = HostGroups::List(vec!["a".into()]);
        assert!(!l.contains(None));
        assert!(!HostGroups::List(vec![]).contains(Some("a")));
        // serialized back the same way
        let c =
            Config::parse("[hosts.h]\ngroups = \"all\"\n[hosts.i]\ngroups = [\"x\"]\n").unwrap();
        let text = toml::to_string_pretty(&c).unwrap();
        assert_eq!(Config::parse(&text).unwrap(), c, "{text}");
        assert!(text.contains("groups = \"all\""), "{text}");
    }

    #[test]
    fn ssh_and_hosts_validation() {
        let bad = |t: &str, needle: &str| {
            let e = Config::parse(t).unwrap_err();
            assert!(e.contains(needle), "{t}: {e}");
        };
        let ok = |t: &str| {
            Config::parse(t).unwrap_or_else(|e| panic!("{t}: {e}"));
        };
        // host names
        ok(&format!("[hosts.{}]", "a".repeat(32)));
        bad(&format!("[hosts.{}]", "a".repeat(33)), "too long");
        bad("[hosts.\"a.b\"]", "letters, digits");
        bad("[hosts.\"a b\"]", "letters, digits");
        bad("[hosts.\"\"]", "must not be empty");
        bad("[hosts.local]", "reserved");
        bad("[hosts.Local]", "reserved");
        ok("[hosts.locals]");
        ok("[hosts.my-local]");
        bad("[hosts.\"ü\"]", "letters, digits");
        // destinations
        bad(
            "[hosts.h]\nssh = \"-oProxyCommand=x\"",
            "must not start with '-'",
        );
        bad("[hosts.h]\nssh = \"a b\"", "whitespace");
        bad("[hosts.h]\nssh = \"a\\tb\"", "whitespace");
        bad("[hosts.h]\nssh = \"a\\u0001\"", "control");
        bad("[hosts.h]\nssh = \"\"", "must not be empty");
        bad("[hosts.-h]", "must not start with '-'");
        ok("[hosts.h]\nssh = \"me@[::1]\"");
        // bin, interval, connect, unknown keys
        bad("[hosts.h]\nbin = \" \"", "bin must not be empty");
        bad("[hosts.h]\nbin = \"a\\nb\"", "control");
        bad(
            &format!("[hosts.h]\nbin = \"/{}\"", "a".repeat(HOST_BIN_MAX)),
            "too long",
        );
        ok(&format!(
            "[hosts.h]\nbin = \"/{}\"",
            "a".repeat(HOST_BIN_MAX - 1)
        ));
        ok("[hosts.h]\nbin = \"/opt/agent swarm/bin\"");
        bad("[hosts.h]\ninterval_ms = 499", "interval_ms");
        ok("[hosts.h]\ninterval_ms = 500");
        bad("[hosts.h]\nconnect = \"always\"", "unknown variant");
        bad("[hosts.h]\nhost = \"x\"", "unknown field");
        bad("[ssh]\ntimeout = 1", "unknown field");
        // [ssh]
        bad("[ssh]\nbinary = \"\"", "binary");
        bad("[ssh]\nargs = [\"--\"]", "not allowed");
        ok("[ssh]\nargs = [\"-F\", \"/x\"]");
        bad("[ssh]\ncommand_timeout_ms = 499", "command_timeout_ms");
        bad("[ssh]\nconnect_timeout_ms = 0", "connect_timeout_ms");
        ok("[ssh]\ncommand_timeout_ms = 500\nconnect_timeout_ms = 500");
        bad("[ssh]\nidle_exit_s = 1", "idle_exit_s");
        bad("[ssh]\nidle_exit_s = 3601", "idle_exit_s");
        ok("[ssh]\nidle_exit_s = 2");
        ok("[ssh]\nidle_exit_s = 3600");
    }

    /// Review finding (third round) 4: a host name that starts with `-` is
    /// read as an option wherever it is given on a command line (and in
    /// every hint that prints it), so it is refused, also when its `ssh`
    /// destination is fine. `-` inside or at the end, and `_` or a digit
    /// first, are names.
    #[test]
    fn host_names_starting_with_a_dash_are_refused() {
        for name in ["-x", "-", "--", "-h", "--json"] {
            let p = host_name_problem(name).unwrap_or_else(|| panic!("{name:?}"));
            assert_eq!(p, format!("host name '{name}' must not start with '-'"));
            let e = Config::parse(&format!("[hosts.\"{name}\"]\nssh = \"box\"\n")).unwrap_err();
            assert!(
                e.contains(&format!(
                    "[hosts.{name}]: host name '{name}' must not start with '-'"
                )),
                "{e}"
            );
        }
        for name in ["a-b", "x-", "_x", "0", "a--"] {
            assert_eq!(host_name_problem(name), None, "{name:?}");
            Config::parse(&format!("[hosts.\"{name}\"]\n")).unwrap();
        }
        // the other rules still come first
        assert!(
            host_name_problem("-a.b")
                .unwrap()
                .contains("letters, digits")
        );
    }

    /// Review finding (third round) 5: a `bin` that starts with `-` is
    /// read as an option by the install's `command -v` (and would put a
    /// second copy beside the one found): refused with how to write such a
    /// file's name; `./-x` and a `-` later in the value are fine.
    #[test]
    fn a_bin_starting_with_a_dash_is_refused() {
        for bin in ["-x", "-", "--version", " -x"] {
            let e = Config::parse(&format!("[hosts.h]\nbin = \"{bin}\"\n")).unwrap_err();
            assert!(
                e.contains("[hosts.h] bin must not start with '-'"),
                "{bin:?}: {e}"
            );
            assert!(e.contains("./"), "{bin:?}: {e}");
        }
        for bin in ["./-x", "~/bin/-x", "/opt/-x", "agent-swarm-dev", "x-"] {
            let c = Config::parse(&format!("[hosts.h]\nbin = \"{bin}\"\n"))
                .unwrap_or_else(|e| panic!("{bin:?}: {e}"));
            assert_eq!(c.hosts["h"].bin, bin);
        }
    }

    #[test]
    fn template_covers_ssh_and_a_commented_host() {
        let c = Config::parse(TEMPLATE).unwrap();
        assert_eq!(c.ssh, SshConfig::default());
        assert!(c.hosts.is_empty());
        assert!(TEMPLATE.contains("\n# [ssh]\n"));
        assert!(!TEMPLATE.contains("\n[ssh]"));
        assert!(TEMPLATE.contains("\n# [hosts.nugget]\n"));
        // uncommenting the example gives a valid host
        let on = TEMPLATE.replace("# [hosts.nugget]\n# ssh = ", "[hosts.nugget]\nssh = ");
        let c = Config::parse(&on).unwrap();
        assert_eq!(c.hosts["nugget"].destination("nugget"), "nugget");
        // `config show` (the serialized config) parses back
        let text = toml::to_string_pretty(&c).unwrap();
        assert_eq!(Config::parse(&text).unwrap(), c);
        // [ssh] is shown only when it is not the default
        assert!(!text.contains("[ssh]"), "{text}");
        let c = Config::parse(
            "[ssh]
idle_exit_s = 5
",
        )
        .unwrap();
        let text = toml::to_string_pretty(&c).unwrap();
        assert!(text.contains("[ssh]"), "{text}");
        assert_eq!(Config::parse(&text).unwrap(), c);
    }

    fn host(ssh: Option<&str>, groups: Option<HostGroups>) -> HostConfig {
        HostConfig {
            ssh: ssh.map(str::to_string),
            groups,
            ..HostConfig::default()
        }
    }

    const HOSTS_FILE: &str = "# my config\ndefault_tool = \"shell\"\n\n[tmux]\nhistory_limit = 100 # short\n\n# the box under the desk\n[hosts.nugget]\nssh = \"nugget\"\n# shown here\ngroups = [\"herald\"]   # just this one\n\n[hosts.falcon]\nconnect = \"auto\"\n\n[keys]\nquit = \"Q\"\n# end\n";

    #[test]
    fn adding_a_host_appends_it_and_touches_nothing_else() {
        let out = add_host_text(HOSTS_FILE, "uplink", &host(Some("me@uplink"), None)).unwrap();
        assert_eq!(
            out,
            format!("{HOSTS_FILE}\n[hosts.uplink]\nssh = \"me@uplink\"\n")
        );
        let c = Config::parse(&out).unwrap();
        assert_eq!(c.hosts.len(), 3);
        // only defaults: the entry still exists
        let out = add_host_text("", "a", &HostConfig::default()).unwrap();
        assert_eq!(out, "[hosts.a]\nbin = \"agent-swarm\"\n");
        assert_eq!(
            Config::parse(&out).unwrap().hosts["a"],
            HostConfig::default()
        );
        // every key that differs from the default
        let h = HostConfig {
            ssh: Some("x".into()),
            bin: "~/bin/agent-swarm".into(),
            groups: Some(HostGroups::List(vec![
                " a ".into(),
                "a".into(),
                String::new(),
            ])),
            connect: ConnectMode::Auto,
            interval_ms: 750,
        };
        let out = add_host_text("x = 1\n", "b", &h).ok();
        assert!(out.is_none(), "an invalid file is refused");
        let out = add_host_text("[tmux]\nwidth = 80\n", "b", &h).unwrap();
        let back = &Config::parse(&out).unwrap().hosts["b"];
        assert_eq!(
            back.groups,
            Some(HostGroups::List(vec!["a".into(), String::new()])),
            "trimmed, duplicates dropped"
        );
        assert_eq!(back.bin, h.bin);
        assert_eq!(back.connect, ConnectMode::Auto);
        assert_eq!(back.interval_ms, 750);
        assert!(out.starts_with("[tmux]\nwidth = 80\n"), "{out}");
        // refused: a taken name, a bad name, a bad entry
        let e = add_host_text(HOSTS_FILE, "nugget", &HostConfig::default()).unwrap_err();
        assert!(e.contains("already a host named 'nugget'"), "{e}");
        assert!(add_host_text(HOSTS_FILE, "a.b", &HostConfig::default()).is_err());
        assert!(add_host_text(HOSTS_FILE, "", &HostConfig::default()).is_err());
        let e = add_host_text(HOSTS_FILE, "c", &host(Some("-x"), None)).unwrap_err();
        assert!(e.contains("invalid") && e.contains("'-'"), "{e}");
        let e = add_host_text(
            HOSTS_FILE,
            "c",
            &HostConfig {
                interval_ms: 10,
                ..HostConfig::default()
            },
        )
        .unwrap_err();
        assert!(e.contains("interval_ms"), "{e}");
        // into an explicit [hosts] table and an inline one
        let out = add_host_text("[hosts]\n", "a", &host(Some("x"), None)).unwrap();
        assert_eq!(
            Config::parse(&out).unwrap().hosts["a"].ssh.as_deref(),
            Some("x")
        );
        let out = add_host_text("hosts = { b = {} }\n", "a", &host(Some("x"), None)).unwrap();
        let c = Config::parse(&out).unwrap();
        assert_eq!(c.hosts.len(), 2, "{out}");
    }

    #[test]
    fn setting_host_groups_edits_one_entry_only() {
        let all = set_host_groups_text(HOSTS_FILE, "nugget", Some(&HostGroups::All)).unwrap();
        assert_eq!(
            all,
            HOSTS_FILE.replace(
                "groups = [\"herald\"]   # just",
                "groups = \"all\"   # just"
            )
        );
        let list = HostGroups::List(vec!["b".into(), " a".into(), "b".into(), String::new()]);
        let out = set_host_groups_text(HOSTS_FILE, "falcon", Some(&list)).unwrap();
        assert_eq!(
            out,
            HOSTS_FILE.replace(
                "connect = \"auto\"\n",
                "connect = \"auto\"\ngroups = [\"b\", \"a\", \"\"]\n"
            )
        );
        // None: not chosen yet; the comment above the entry stays
        let out = set_host_groups_text(HOSTS_FILE, "nugget", None).unwrap();
        assert_eq!(Config::parse(&out).unwrap().hosts["nugget"].groups, None);
        assert!(out.contains("# shown here\n"), "{out}");
        assert!(!out.contains("herald"), "{out}");
        // unchanged when nothing changes; a missing host is an error
        assert_eq!(
            set_host_groups_text(HOSTS_FILE, "falcon", None).unwrap(),
            HOSTS_FILE
        );
        let e = set_host_groups_text(HOSTS_FILE, "nope", Some(&HostGroups::All)).unwrap_err();
        assert!(e.contains("no host named 'nope'"), "{e}");
        let e = set_host_groups_text(
            HOSTS_FILE,
            "falcon",
            Some(&HostGroups::List(vec!["a\u{7}".into()])),
        )
        .unwrap_err();
        assert!(e.contains("control"), "{e}");
    }

    #[test]
    fn setting_host_bin_edits_one_entry_only() {
        // a new key in an entry that has none
        let out = set_host_bin_text(HOSTS_FILE, "falcon", "~/.local/bin/agent-swarm").unwrap();
        assert_eq!(
            out,
            HOSTS_FILE.replace(
                "connect = \"auto\"\n",
                "connect = \"auto\"\nbin = \"~/.local/bin/agent-swarm\"\n"
            )
        );
        assert_eq!(
            Config::parse(&out).unwrap().hosts["falcon"].bin,
            "~/.local/bin/agent-swarm"
        );
        // an existing value is replaced in place, its comment kept
        let text = "[hosts.a]\nbin = \"agent-swarm\"  # on PATH\nssh = \"x\"\n";
        let out = set_host_bin_text(text, "a", " /opt/as/agent-swarm ").unwrap();
        assert_eq!(
            out,
            "[hosts.a]\nbin = \"/opt/as/agent-swarm\"  # on PATH\nssh = \"x\"\n"
        );
        // the same value: unchanged text
        assert_eq!(
            set_host_bin_text(&out, "a", "/opt/as/agent-swarm").unwrap(),
            out
        );
        // a host written as dotted keys, and an inline table
        let out = set_host_bin_text("[hosts]\na.ssh = \"x\"\n", "a", "/b").unwrap();
        assert_eq!(Config::parse(&out).unwrap().hosts["a"].bin, "/b");
        assert_eq!(
            Config::parse(&out).unwrap().hosts["a"].ssh.as_deref(),
            Some("x")
        );
        let out = set_host_bin_text("hosts = { a = { ssh = \"x\" } }\n", "a", "/b").unwrap();
        assert_eq!(Config::parse(&out).unwrap().hosts["a"].bin, "/b");
        // refused: no such host, an empty or control-character value, a
        // file that does not parse
        let e = set_host_bin_text(HOSTS_FILE, "nope", "/b").unwrap_err();
        assert!(e.contains("no host named 'nope'"), "{e}");
        let e = set_host_bin_text(HOSTS_FILE, "falcon", "  ").unwrap_err();
        assert!(e.contains("bin must not be empty"), "{e}");
        let e = set_host_bin_text(HOSTS_FILE, "falcon", "/a\u{1b}b").unwrap_err();
        assert!(e.contains("control"), "{e}");
        assert!(set_host_bin_text("[hosts\n", "a", "/b").is_err());
        assert!(set_host_bin_text("", "a", "/b").is_err());
    }

    /// Two machines among other settings, with comments.
    const TWO_HOSTS: &str = "# my config\ndefault_tool = \"shell\"\n\n[tmux]\nhistory_limit = 100 # short\n\n# the box in the lab\n[hosts.lab]\nssh = \"lab\"\n# shown here\ngroups = [\"home\"]   # just this one\n\n[hosts.cluster]\nconnect = \"auto\"\n\n[keys]\nquit = \"Q\"\n# end\n";

    #[test]
    fn renaming_a_host_keeps_its_keys_comments_and_place() {
        let out = rename_host_text(TWO_HOSTS, "lab", "office").unwrap();
        assert_eq!(out, TWO_HOSTS.replace("[hosts.lab]", "[hosts.office]"));
        let (before, after) = (
            Config::parse(TWO_HOSTS).unwrap(),
            Config::parse(&out).unwrap(),
        );
        assert_eq!(after.hosts["office"], before.hosts["lab"]);
        assert_eq!(after.hosts["cluster"], before.hosts["cluster"]);
        assert!(!after.hosts.contains_key("lab"));
        // the last one, and back again: the file as it was
        let out = rename_host_text(&out, "cluster", "spare").unwrap();
        let out = rename_host_text(&out, "spare", "cluster").unwrap();
        let out = rename_host_text(&out, "office", "lab").unwrap();
        assert_eq!(out, TWO_HOSTS);
        // written without headers of their own: dotted keys (under
        // `[hosts]` and at the top), an inline table; the order stays
        let text = "[hosts]\n# first\na.ssh = \"x\"  # a's\nb.bin = \"/b\"\n";
        let out = rename_host_text(text, "a", "z").unwrap();
        assert_eq!(
            out,
            "[hosts]\n# first\nz.ssh = \"x\"  # a's\nb.bin = \"/b\"\n"
        );
        let text = "hosts.a.ssh = \"x\"\nhosts.b.ssh = \"y\"\n";
        let out = rename_host_text(text, "a", "z").unwrap();
        assert_eq!(out, "hosts.z.ssh = \"x\"\nhosts.b.ssh = \"y\"\n");
        let text = "hosts = { a = { ssh = \"x\" }, b = { bin = \"/b\" } }\n";
        let out = rename_host_text(text, "a", "z").unwrap();
        let c = Config::parse(&out).unwrap();
        assert_eq!(c.hosts["z"].ssh.as_deref(), Some("x"));
        assert_eq!(c.hosts["b"].bin, "/b");
        assert!(out.find("z =").unwrap() < out.find("b =").unwrap(), "{out}");
        // a quoted name in the header
        let out = rename_host_text("[hosts.\"a\"]\nssh = \"x\"\n", "a", "z").unwrap();
        assert_eq!(out, "[hosts.z]\nssh = \"x\"\n");
        // refused: no such host, a taken, reserved or bad new name, a
        // file that does not parse
        let e = rename_host_text(TWO_HOSTS, "nope", "z").unwrap_err();
        assert!(e.contains("no host named 'nope'"), "{e}");
        let e = rename_host_text(TWO_HOSTS, "lab", "cluster").unwrap_err();
        assert!(e.contains("already a host named 'cluster'"), "{e}");
        let e = rename_host_text(TWO_HOSTS, "lab", "lab").unwrap_err();
        assert!(e.contains("already a host named 'lab'"), "{e}");
        for (bad, needle) in [
            ("local", "reserved"),
            ("Local", "reserved"),
            ("a.b", "letters, digits"),
            ("-x", "must not start with '-'"),
            ("", "must not be empty"),
        ] {
            let e = rename_host_text(TWO_HOSTS, "lab", bad).unwrap_err();
            assert!(e.contains(needle), "{bad:?}: {e}");
        }
        assert!(rename_host_text("[hosts\n", "a", "z").is_err());
        assert!(rename_host_text("", "a", "z").is_err());
    }

    #[test]
    fn set_host_connect_needs_the_entry() {
        let out = set_host_connect_text(TWO_HOSTS, "lab", ConnectMode::Auto).unwrap();
        assert_eq!(
            Config::parse(&out).unwrap().hosts["lab"].connect,
            ConnectMode::Auto
        );
        // the default removes the key: the file as it was
        let out = set_host_connect_text(&out, "lab", ConnectMode::Manual).unwrap();
        assert_eq!(out, TWO_HOSTS);
        // no entry: refused, no entry of the name alone is made
        let e = set_host_connect_text(TWO_HOSTS, "gone", ConnectMode::Auto).unwrap_err();
        assert!(e.contains("no host named 'gone'"), "{e}");
    }

    #[test]
    fn rename_host_writes_through_symlinks_and_leaves_the_file_on_error() {
        let dir = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let lock = data.path().join("config.lock");
        let target = dir.path().join("dotfiles.toml");
        std::fs::write(&target, TWO_HOSTS).unwrap();
        let link = dir.path().join("config.toml");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        rename_host(&link, &lock, "lab", "office").unwrap();
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        let hosts = Config::load(&link).unwrap().hosts;
        assert_eq!(hosts.keys().collect::<Vec<_>>(), ["cluster", "office"]);
        let before = std::fs::read_to_string(&target).unwrap();
        assert!(rename_host(&link, &lock, "lab", "x").is_err());
        assert!(rename_host(&link, &lock, "office", "cluster").is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), before);
    }

    #[test]
    fn set_host_bin_writes_through_symlinks_and_leaves_the_file_on_error() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let lock = data.path().join("config.lock");
        let target = dir.path().join("dotfiles.toml");
        std::fs::write(&target, HOSTS_FILE).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o640)).unwrap();
        let link = dir.path().join("config.toml");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        set_host_bin(&link, &lock, "nugget", "~/bin/as").unwrap();
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o640
        );
        assert_eq!(Config::load(&link).unwrap().hosts["nugget"].bin, "~/bin/as");
        let before = std::fs::read_to_string(&target).unwrap();
        assert!(set_host_bin(&link, &lock, "zzz", "/x").is_err());
        assert!(set_host_bin(&link, &lock, "nugget", "").is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), before);
        // a missing file has no hosts: an error, nothing created
        let missing = dir.path().join("none.toml");
        assert!(set_host_bin(&missing, &lock, "a", "/x").is_err());
        assert!(!missing.exists());
    }

    #[test]
    fn removing_a_host_keeps_the_rest_and_its_header_comment() {
        let out = remove_table_at(HOSTS_FILE, &["hosts", "nugget"]).unwrap();
        assert_eq!(
            out,
            "# my config\ndefault_tool = \"shell\"\n\n[tmux]\nhistory_limit = 100 # short\n\n# the box under the desk\n[hosts.falcon]\nconnect = \"auto\"\n\n[keys]\nquit = \"Q\"\n# end\n"
        );
        let c = Config::parse(&out).unwrap();
        assert_eq!(c.hosts.keys().collect::<Vec<_>>(), ["falcon"]);
        // the last host: the implicit [hosts] goes with it
        let out = remove_table_at(&out, &["hosts", "falcon"]).unwrap();
        assert!(!out.contains("hosts"), "{out}");
        assert!(Config::parse(&out).unwrap().hosts.is_empty());
        assert!(out.contains("# the box under the desk\n"), "{out}");
        assert!(out.ends_with("[keys]\nquit = \"Q\"\n# end\n"), "{out}");
        // a missing table: unchanged
        assert_eq!(
            remove_table_at(HOSTS_FILE, &["hosts", "x"]).unwrap(),
            HOSTS_FILE
        );
        assert_eq!(remove_table_at("", &["hosts", "x"]).unwrap(), "");
        // an explicit [hosts] header stays
        let out = remove_table_at("[hosts]\n[hosts.a]\nbin = \"x\"\n", &["hosts", "a"]).unwrap();
        assert_eq!(out, "[hosts]\n");
        // the last table of the file, with a comment above it
        let out =
            remove_table_at("a = 1\n\n# gone\n[hosts.a]\nbin = \"x\"\n", &["hosts", "a"]).unwrap();
        assert_eq!(out, "a = 1\n\n# gone\n");
        assert!(remove_table_at("[x\n", &["hosts", "a"]).is_err());
    }

    #[test]
    fn host_file_edits_write_through_symlinks_and_keep_the_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let lock = data.path().join("config.lock");
        // a missing file is created
        let p = dir.path().join("new/config.toml");
        add_host(&p, &lock, "a", &host(Some("x"), None)).unwrap();
        assert_eq!(
            Config::load(&p).unwrap().hosts["a"].ssh.as_deref(),
            Some("x")
        );
        assert_eq!(
            std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // through a symlink, mode kept
        let target = dir.path().join("dotfiles.toml");
        std::fs::write(&target, HOSTS_FILE).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o640)).unwrap();
        let link = dir.path().join("config.toml");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        add_host(&link, &lock, "b", &HostConfig::default()).unwrap();
        set_host_groups(&link, &lock, "b", Some(&HostGroups::All)).unwrap();
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o640
        );
        let c = Config::load(&link).unwrap();
        assert_eq!(c.hosts["b"].groups, Some(HostGroups::All));
        assert!(remove_host(&link, &lock, "b").unwrap());
        assert!(!remove_host(&link, &lock, "b").unwrap());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), HOSTS_FILE);
        // errors leave the file alone
        assert!(add_host(&link, &lock, "nugget", &HostConfig::default()).is_err());
        assert!(set_host_groups(&link, &lock, "zzz", None).is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), HOSTS_FILE);
        std::fs::write(&target, "[hosts\n").unwrap();
        assert!(remove_host(&link, &lock, "a").is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "[hosts\n");
    }

    /// `[ssh] args` is an allow list: flags that set options directly would
    /// override the guard and the control settings (`-S`, `-M`, `-O`,
    /// `-q`, `-J`, ...).
    #[test]
    fn ssh_args_allow_only_options_that_cannot_undo_the_guard() {
        let args = |list: &[&str]| {
            let words: Vec<String> = list.iter().map(|a| format!("{a:?}")).collect();
            format!("[ssh]\nargs = [{}]", words.join(", "))
        };
        for list in [
            &["-F", "/x/cfg"][..],
            &["-F/x/cfg"],
            &["-o", "ProxyJump=bastion"],
            &["-oProxyJump=bastion", "-o", "LogLevel=ERROR"],
            &["-i", "~/.ssh/k", "-p", "2222", "-l", "me"],
            &["-i~/.ssh/k", "-p2222", "-lme", "-4"],
            &["-6"],
            &[],
        ] {
            Config::parse(&args(list)).unwrap_or_else(|e| panic!("{list:?}: {e}"));
        }
        for (list, word) in [
            (&["-J", "bastion"][..], "-J"),
            (&["-Jbastion"], "-Jbastion"),
            (&["-S", "/x.sock"], "-S"),
            (&["-M"], "-M"),
            (&["-O", "exit"], "-O"),
            (&["-q"], "-q"),
            (&["-v"], "-v"),
            (&["-tt"], "-tt"),
            (&["-f"], "-f"),
            (&["-N"], "-N"),
            (&["-46"], "-46"),
            (&["-F", "/x", "-qF/y"], "-qF/y"),
            (&["nugget"], "nugget"),
            (&["--"], "--"),
            (&["-o"], "-o"),
            (&["-F", "/x", "-p"], "-p"),
        ] {
            let e = Config::parse(&args(list)).unwrap_err();
            assert!(e.contains(&format!("{word:?}")), "{list:?}: {e}");
            assert!(e.contains("[ssh] args"), "{e}");
        }
        let e = Config::parse(&args(&["-J", "bastion"])).unwrap_err();
        assert!(
            e.contains("-o Option=value") && e.contains("-o ProxyJump="),
            "{e}"
        );
        let e = Config::parse(&args(&["-o"])).unwrap_err();
        assert!(e.contains("needs a value"), "{e}");
    }

    /// R6: `-o` options that change how a call runs (it would not run the
    /// command, would drop its stdin, or would bind ports) are refused, in
    /// every form and letter case.
    #[test]
    fn ssh_args_refuse_options_that_change_how_a_call_runs() {
        let args = |list: &[&str]| {
            let words: Vec<String> = list.iter().map(|a| format!("{a:?}")).collect();
            format!("[ssh]\nargs = [{}]", words.join(", "))
        };
        for name in [
            "ForkAfterAuthentication",
            "StdinNull",
            "SessionType",
            "LocalForward",
            "RemoteForward",
            "DynamicForward",
        ] {
            let lower = name.to_lowercase();
            for list in [
                vec!["-o".to_string(), format!("{name}=yes")],
                vec!["-o".to_string(), format!("{lower} yes")],
                vec!["-o".to_string(), format!("{} = 1", name.to_uppercase())],
                vec!["-o".to_string(), format!("{name}\tyes")],
                vec![format!("-o{name}=yes")],
                vec!["-F".into(), "/x".into(), format!("-o{lower}=x")],
            ] {
                let list: Vec<&str> = list.iter().map(String::as_str).collect();
                let e = Config::parse(&args(&list))
                    .err()
                    .unwrap_or_else(|| panic!("{list:?} was accepted"));
                assert!(
                    e.contains("[ssh] args") && e.contains(name),
                    "{list:?}: {e}"
                );
                assert!(e.contains("changes how"), "{e}");
            }
        }
        // names that only start the same, and other options, are fine
        for list in [
            &["-o", "LocalCommand=true"][..],
            &["-o", "StdinNullX=1"],
            &["-oSessionTypes=1"],
            &["-o", "ForwardAgent=no"],
            &["-o", "ExitOnForwardFailure=yes"],
        ] {
            Config::parse(&args(list)).unwrap_or_else(|e| panic!("{list:?}: {e}"));
        }
    }

    /// ssh removes double quotes around and inside an option's name
    /// (measured, OpenSSH 10.6p1: `-o '"StdinNull" yes'` and
    /// `-o 'Stdin"Null" yes'` both set `stdinnull yes`): a quoted name is
    /// refused for its form, whatever the name, in every form.
    #[test]
    fn ssh_args_refuse_a_quoted_option_name() {
        let args = |list: &[&str]| {
            let words: Vec<String> = list.iter().map(|a| format!("{a:?}")).collect();
            format!("[ssh]\nargs = [{}]", words.join(", "))
        };
        for name in ["StdinNull", "LocalForward", "SessionType"] {
            let lower = name.to_lowercase();
            let (head, tail) = name.split_at(5);
            for list in [
                vec!["-o".to_string(), format!("\"{name}\" yes")],
                vec!["-o".to_string(), format!("{head}\"{tail}\" yes")],
                vec!["-o".to_string(), format!("\"\"{name} yes")],
                vec!["-o".to_string(), format!("  \"{lower}\"\tyes")],
                vec!["-o".to_string(), format!("\"{}\"=yes", name.to_uppercase())],
                vec!["-o".to_string(), format!("{name}\"\"=yes")],
                vec![format!("-o\"{name}\"=yes")],
                vec![format!("-o{head}\"{tail}\" yes")],
                vec!["-F".into(), "/x".into(), format!("-o\"{lower}\"=x")],
            ] {
                let list: Vec<&str> = list.iter().map(String::as_str).collect();
                let e = Config::parse(&args(&list))
                    .err()
                    .unwrap_or_else(|| panic!("{list:?} was accepted"));
                assert!(
                    e.contains("[ssh] args") && e.contains("Name=value"),
                    "{list:?}: {e}"
                );
            }
        }
        // harmless names are refused quoted too: the form decides
        for list in [
            &["-o", "\"StdinNullX\"=1"][..],
            &["-o", "\"ForwardAgent\" no"],
        ] {
            let e = Config::parse(&args(list)).unwrap_err();
            assert!(e.contains("Name=value"), "{list:?}: {e}");
        }
        // quotes after the name are fine
        for list in [
            &["-o", "ProxyCommand=\"/usr/bin/nc\" %h %p"][..],
            &["-o", "User=\"me\""],
        ] {
            Config::parse(&args(list)).unwrap_or_else(|e| panic!("{list:?}: {e}"));
        }
    }

    /// ssh reads option text in ways a name check cannot follow (measured,
    /// OpenSSH 10.6: each of the first nine sets `stdinnull yes` or
    /// `sessiontype none`), so only a plain `Name=value` or `Name value`
    /// is accepted.
    #[test]
    fn ssh_args_refuse_an_option_not_written_plainly() {
        let args = |list: &[&str]| {
            let words: Vec<String> = list.iter().map(|a| format!("{a:?}")).collect();
            format!("[ssh]\nargs = [{}]", words.join(", "))
        };
        let mut wrong = Vec::new();
        for text in [
            "\"StdinNull\"yes",
            "Stdin\"Null\"yes",
            "=StdinNull yes",
            " = StdinNull yes",
            "\nStdinNull yes",
            "\rStdinNull yes",
            "StdinNull\ryes",
            "StdinNull\nyes",
            "\"SessionType\"none",
            "==StdinNull yes",
            "#StdinNull yes",
            "ſtdinNull=yes",
            "StdinNull",
            "",
        ] {
            let mut lists = vec![vec!["-o".to_string(), text.to_string()]];
            if !text.is_empty() {
                lists.push(vec![format!("-o{text}")]); // a bare -o needs a value
            }
            for list in lists {
                let list: Vec<&str> = list.iter().map(String::as_str).collect();
                let Err(e) = Config::parse(&args(&list)) else {
                    wrong.push(format!("{list:?} accepted"));
                    continue;
                };
                // the refusal is about the form and shows the word
                let word = list.last().copied().unwrap_or_default();
                if !(e.contains("[ssh] args")
                    && e.contains("Name=value")
                    && e.contains(&format!("{word:?}")))
                {
                    wrong.push(format!("{list:?} refused as: {e}"));
                }
            }
        }
        assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
        // plain forms stay accepted, quotes after the name too, and a
        // refused name inside a value stays a value
        for list in [
            &["-o", "ProxyJump=host"][..],
            &["-o", "ProxyCommand=\"/usr/bin/nc\" %h %p"],
            &["-o", "User=\"me\""],
            &["-o", "ForwardAgent no"],
            &["-o", "ForwardAgent = no"],
            &["-o", "ForwardAgent\tno"],
            &["-oServerAliveInterval=5"],
            &["-o", "SendEnv=A StdinNull yes"],
            &["-o", "SetEnv=StdinNull=yes"],
            &["-o", "ProxyJump=StdinNull=yes"],
        ] {
            Config::parse(&args(list)).unwrap_or_else(|e| panic!("{list:?}: {e}"));
        }
    }

    /// ssh skips spaces and tabs before an option's name (measured,
    /// OpenSSH 10.6: ` StdinNull yes`, `\tStdinNull yes` and
    /// `   StdinNull=yes` all set `stdinnull yes`; ` User=me` sets the
    /// user), so they are skipped here too and the name after them is
    /// checked; any other character before the name is still refused.
    #[test]
    fn ssh_args_skip_blanks_before_an_option_name() {
        // a TOML string: every character outside printable ASCII as \uXXXX
        // (Rust's `{:?}` writes `\u{a0}`, which TOML does not read)
        let toml_str = |a: &str| {
            let mut s = String::from("\"");
            for c in a.chars() {
                match c {
                    '"' | '\\' => s.extend(['\\', c]),
                    ' '..='~' => s.push(c),
                    _ => s.push_str(&format!("\\u{:04X}", u32::from(c))),
                }
            }
            s.push('"');
            s
        };
        let args = |list: &[&str]| {
            let words: Vec<String> = list.iter().map(|a| toml_str(a)).collect();
            format!("[ssh]\nargs = [{}]", words.join(", "))
        };
        let mut wrong = Vec::new();
        for list in [
            &["-o User=me"][..],
            &["-o", " User=me"],
            &["-o", "\tUser=me"],
            &["-o", "  ServerAliveInterval 5"],
            &["-o \t ProxyJump=host"],
        ] {
            if let Err(e) = Config::parse(&args(list)) {
                wrong.push(format!("{list:?} refused: {e}"));
            }
        }
        // refused by name, in every blank form
        let mut by_name: Vec<(Vec<String>, &str)> = vec![
            (vec!["-o StdinNull yes".into()], "StdinNull"),
            (vec!["-o".into(), " StdinNull=yes".into()], "StdinNull"),
            (vec!["-o".into(), "\t StdinNull yes".into()], "StdinNull"),
        ];
        for (i, (name, value)) in [
            ("ForkAfterAuthentication", "yes"),
            ("StdinNull", "yes"),
            ("SessionType", "none"),
            ("LocalForward", "1234 localhost:22"),
            ("RemoteForward", "1234 localhost:22"),
            ("DynamicForward", "1235"),
        ]
        .into_iter()
        .enumerate()
        {
            let text = match i % 3 {
                0 => format!(" {name}={value}"),
                1 => format!("\t{} {value}", name.to_lowercase()),
                _ => format!(" \t {name} = {value}"),
            };
            by_name.push((vec!["-o".into(), text.clone()], name));
            by_name.push((vec![format!("-o{text}")], name));
        }
        for r in SSH_REFUSED_OPTIONS {
            assert!(by_name.iter().any(|(_, n)| *n == r), "{r} not covered");
        }
        for (list, name) in &by_name {
            let list: Vec<&str> = list.iter().map(String::as_str).collect();
            match Config::parse(&args(&list)) {
                Ok(_) => wrong.push(format!("{list:?} accepted")),
                Err(e) if e.contains(name) && e.contains("changes how") => {}
                Err(e) => wrong.push(format!("{list:?} refused as: {e}")),
            }
        }
        // anything else before the name is still refused for the form
        for list in [
            &["-o", " =StdinNull yes"][..],
            &["-o", " \nStdinNull yes"],
            &["-o", "\nStdinNull yes"],
            &["-o", " \"StdinNull\" yes"],
            &["-o", " #StdinNull yes"],
            &["-o", " "],
            &["-o", "\t"],
            &["-o", ""],
            &["-o", "\u{a0}StdinNull yes"],
            &["-o", " \u{a0}User=me"],
            &["-o", " \rUser=me"],
            &["-o \u{b}User=me"],
        ] {
            match Config::parse(&args(list)) {
                Ok(_) => wrong.push(format!("{list:?} accepted")),
                Err(e) if e.contains("Name=value") => {}
                Err(e) => wrong.push(format!("{list:?} refused as: {e}")),
            }
        }
        assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
    }

    /// A host written with dotted keys under `[hosts]` does not vanish
    /// when its last key is removed.
    #[test]
    fn removing_the_last_key_of_a_dotted_host_keeps_the_host() {
        for text in [
            "[hosts]\nnugget.groups = \"all\"\n\n[keys]\nquit = \"Q\"\n",
            "hosts.nugget.groups = \"all\"\n\n[keys]\nquit = \"Q\"\n",
            "[hosts]\nnugget.groups = \"all\"\nfalcon.bin = \"x\"\n",
            "[hosts]\nnugget = { groups = \"all\" }\n",
        ] {
            let out = set_host_groups_text(text, "nugget", None).unwrap();
            let c = Config::parse(&out).unwrap();
            let h = c
                .hosts
                .get("nugget")
                .unwrap_or_else(|| panic!("the host vanished:\n{text}\n->\n{out}"));
            assert_eq!(h.groups, None, "{out}");
            assert_eq!(c.keys.is_empty(), !text.contains("[keys]"), "{out}");
            if text.contains("falcon") {
                assert_eq!(c.hosts["falcon"].bin, "x");
            }
        }
        // removing one dotted host keeps the others
        let text = "[hosts]\nnugget.groups = \"all\"\nfalcon.bin = \"x\"\n";
        let out = remove_table_at(text, &["hosts", "nugget"]).unwrap();
        let c = Config::parse(&out).unwrap();
        assert_eq!(c.hosts.keys().collect::<Vec<_>>(), ["falcon"], "{out}");
        let text = "hosts.nugget.bin = \"y\"\nhosts.falcon.bin = \"x\"\n";
        let out = remove_table_at(text, &["hosts", "nugget"]).unwrap();
        let c = Config::parse(&out).unwrap();
        assert_eq!(c.hosts.keys().collect::<Vec<_>>(), ["falcon"], "{out}");
    }

    /// R7: adding a host to an inline `hosts` table keeps the comments at
    /// the end of the file.
    #[test]
    fn adding_a_host_to_an_inline_hosts_table_keeps_the_closing_comments() {
        let text = "hosts = { b = {} }\n\n[keys]\nquit = \"Q\"\n# my notes\n";
        let out = add_host_text(text, "a", &host(Some("me@a"), None)).unwrap();
        assert!(out.ends_with("quit = \"Q\"\n# my notes\n"), "{out}");
        let c = Config::parse(&out).unwrap();
        assert_eq!(c.hosts.keys().collect::<Vec<_>>(), ["a", "b"], "{out}");
        assert_eq!(c.hosts["a"].destination("a"), "me@a");
        // a table of its own still takes them along (unchanged)
        let text = "[keys]\nquit = \"Q\"\n# my notes\n";
        let out = add_host_text(text, "a", &host(None, None)).unwrap();
        assert!(out.contains("# my notes\n"), "{out}");
    }

    /// R9: the comment of a host written with dotted keys stays with the
    /// hosts when that host is removed (on the next key of the table).
    #[test]
    fn removing_a_dotted_host_keeps_its_comment_with_the_hosts() {
        let text = "[hosts]\n# about nugget\nnugget.bin = \"y\"\nfalcon.bin = \"x\"\n";
        let out = remove_table_at(text, &["hosts", "nugget"]).unwrap();
        assert_eq!(out, "[hosts]\n# about nugget\nfalcon.bin = \"x\"\n");
        // the last one: before the next table
        let text = "[hosts]\nfalcon.bin = \"x\"\n# about nugget\nnugget.bin = \"y\"\n\n[keys]\nquit = \"Q\"\n";
        let out = remove_table_at(text, &["hosts", "nugget"]).unwrap();
        assert!(out.contains("# about nugget\n"), "{out}");
        let c = Config::parse(&out).unwrap();
        assert_eq!(c.hosts.keys().collect::<Vec<_>>(), ["falcon"], "{out}");
        assert_eq!(c.keys.len(), 1, "{out}");
        // the last line of the file
        let text = "[hosts]\nfalcon.bin = \"x\"\n# about nugget\nnugget.bin = \"y\"\n";
        let out = remove_table_at(text, &["hosts", "nugget"]).unwrap();
        assert_eq!(out, "[hosts]\nfalcon.bin = \"x\"\n# about nugget\n");
        // dotted from the top of the file, comments of every line kept
        let text = "# about nugget\nhosts.nugget.bin = \"y\"\n# its key\nhosts.nugget.ssh = \"n\"\nhosts.falcon.bin = \"x\"\n";
        let out = remove_table_at(text, &["hosts", "nugget"]).unwrap();
        assert_eq!(out, "# about nugget\n# its key\nhosts.falcon.bin = \"x\"\n");
        // an inline table
        let text = "[hosts]\n# about nugget\nnugget = { bin = \"y\" }\nfalcon = { bin = \"x\" }\n";
        let out = remove_table_at(text, &["hosts", "nugget"]).unwrap();
        assert!(out.contains("# about nugget\n"), "{out}");
        assert_eq!(
            Config::parse(&out)
                .unwrap()
                .hosts
                .keys()
                .collect::<Vec<_>>(),
            ["falcon"]
        );
    }

    /// R9: editing a dotted host keeps a comment between its keys with the
    /// hosts (on the next key of that table), not at the end of the file.
    #[test]
    fn editing_a_dotted_host_keeps_its_comments_with_the_hosts() {
        let text = "[hosts]\nnugget.ssh = \"x\"\n# shown here\nnugget.groups = [\"a\"]\nfalcon.ssh = \"y\"\n\n[keys]\nquit = \"Q\"\n";
        let out = set_host_groups_text(text, "nugget", None).unwrap();
        assert_eq!(
            out,
            "[hosts]\nnugget.ssh = \"x\"\n# shown here\nfalcon.ssh = \"y\"\n\n[keys]\nquit = \"Q\"\n"
        );
    }

    /// K4: two writers of the file at the same time (two TUIs, a TUI and
    /// `host groups`), each changing other keys (here: adding different
    /// machines), each change it from what they read: none loses the
    /// other's change. (Two writers of the same machine's `groups` replace
    /// the list whole: the last one wins; see [`rewrite_config`].)
    #[test]
    fn two_writers_at_the_same_time_keep_both_changes() {
        let dir = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let lock = data.path().join("config.lock");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "").unwrap();
        let writers: Vec<_> = ["a", "b"]
            .into_iter()
            .map(|w| {
                let path = path.clone();
                let lock = lock.clone();
                std::thread::spawn(move || {
                    for i in 0..50 {
                        add_host(&path, &lock, &format!("{w}{i}"), &HostConfig::default()).unwrap();
                    }
                })
            })
            .collect();
        for h in writers {
            h.join().unwrap();
        }
        let hosts = Config::load(&path).unwrap().hosts;
        assert_eq!(
            hosts.len(),
            100,
            "changes lost: {} of 100 kept",
            hosts.len()
        );
        // (the lock file is in the data directory: none sits next to it)
        assert_eq!(entries(dir.path()), ["config.toml"]);
        assert_eq!(entries(data.path()), ["config.lock"]);
    }

    /// K4: a writer through a link takes the same lock file as every other
    /// writer (it waits while that is held), and neither the link's nor
    /// the real file's directory gains a file.
    #[test]
    fn a_linked_config_takes_the_lock_file_and_neither_directory_gains_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let lock = data.path().join("config.lock");
        let real = dir.path().join("dotfiles");
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("agent.toml"), "").unwrap();
        let link = dir.path().join("config.toml");
        std::os::unix::fs::symlink(real.join("agent.toml"), &link).unwrap();
        let held = hold_lock_file(&lock);
        let start = std::time::Instant::now();
        rewrite_config_waiting(&link, &lock, std::time::Duration::from_millis(300), |_| {
            Ok("default_tool = \"shell\"\n".into())
        })
        .unwrap();
        // it waited the whole time: the lock it wanted was the held one
        assert!(start.elapsed() >= std::time::Duration::from_millis(300));
        drop(held);
        add_host(&link, &lock, "nugget", &HostConfig::default()).unwrap();
        assert!(link.is_symlink());
        assert_eq!(entries(&real), ["agent.toml"]);
        assert_eq!(entries(dir.path()), ["config.toml", "dotfiles"]);
        assert_eq!(entries(data.path()), ["config.lock"]);
    }

    /// K4: in a directory that cannot be written an edit fails or succeeds
    /// as without the lock (which is still taken: its file is in the data
    /// directory): a change fails to be written, an edit that changes
    /// nothing succeeds, and nothing is created next to the config.
    #[test]
    fn a_config_in_a_read_only_directory_is_edited_as_without_a_lock() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let lock = data.path().join("config.lock");
        let ro = dir.path().join("ro");
        std::fs::create_dir(&ro).unwrap();
        let path = ro.join("config.toml");
        std::fs::write(&path, HOSTS_FILE).unwrap();
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o500)).unwrap();
        let changed = set_host_bin(&path, &lock, "nugget", "~/bin/other");
        let same = rewrite_config(&path, &lock, |t| Ok(t.to_string()));
        let refused = set_host_bin(&path, &lock, "zzz", "/x");
        let left = entries(&ro);
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o700)).unwrap();
        let e = changed.unwrap_err().to_string();
        assert!(e.starts_with("writing "), "{e}");
        assert!(same.is_ok(), "{same:?}");
        assert!(
            refused
                .unwrap_err()
                .to_string()
                .contains("no host named 'zzz'")
        );
        assert_eq!(left, ["config.toml"]);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), HOSTS_FILE);
    }

    /// Hold the lock file `lock` as another process's writer does (an
    /// exclusive `flock`), creating it if missing.
    fn hold_lock_file(lock: &Path) -> std::fs::File {
        let f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock)
            .unwrap();
        rustix::fs::flock(&f, rustix::fs::FlockOperation::NonBlockingLockExclusive).unwrap();
        f
    }

    /// The names of the entries of `dir`, sorted.
    fn entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// Saving keys (a rebind in the TUI) leaves no second file next to the
    /// config: the last commit wrote it without a lock file, and someone
    /// without other machines must see no difference.
    #[test]
    fn saving_keys_leaves_the_config_alone_in_its_directory() {
        let dir = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let lock = data.path().join("config.lock");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "").unwrap();
        save_keys(&path, &lock, &[edit("quit", Some(&["Q"]))]).unwrap();
        save_table(
            &path,
            &lock,
            "notify",
            &[("desktop".into(), Some(TableValue::Bool(true)))],
        )
        .unwrap();
        assert_eq!(entries(dir.path()), ["config.toml"]);
        let c = Config::load(&path).unwrap();
        assert!(c.notify.desktop);
        assert_eq!(c.keys.len(), 1);
    }

    /// A config linked into a dotfiles checkout gains no file there (it
    /// would show as untracked) nor next to the link.
    #[test]
    fn editing_a_linked_config_adds_no_file_to_either_directory() {
        let dir = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let lock = data.path().join("config.lock");
        let real = dir.path().join("dotfiles");
        let conf = dir.path().join("conf");
        std::fs::create_dir(&real).unwrap();
        std::fs::create_dir(&conf).unwrap();
        std::fs::write(real.join("agent.toml"), "").unwrap();
        let link = conf.join("config.toml");
        std::os::unix::fs::symlink(real.join("agent.toml"), &link).unwrap();
        add_host(&link, &lock, "nugget", &HostConfig::default()).unwrap();
        save_keys(&link, &lock, &[edit("quit", Some(&["Q"]))]).unwrap();
        assert_eq!(entries(&real), ["agent.toml"]);
        assert_eq!(entries(&conf), ["config.toml"]);
        assert!(link.is_symlink());
        let c = Config::load(&real.join("agent.toml")).unwrap();
        assert_eq!(c.hosts.keys().collect::<Vec<_>>(), ["nugget"]);
    }

    /// An edit that changes nothing writes nothing and creates nothing.
    #[test]
    fn an_edit_that_changes_nothing_creates_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let lock = data.path().join("config.lock");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, HOSTS_FILE).unwrap();
        save_keys(&path, &lock, &[edit("quit", Some(&["Q"]))]).unwrap();
        set_host_groups(
            &path,
            &lock,
            "nugget",
            Some(&HostGroups::List(vec!["herald".into()])),
        )
        .unwrap();
        assert_eq!(entries(dir.path()), ["config.toml"]);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), HOSTS_FILE);
    }

    /// `config init` writes only tables the last commit knew: an older
    /// agent-swarm refuses an unknown top-level key (`deny_unknown_fields`),
    /// so a table that only repeats defaults ([ssh]) must stay commented.
    #[test]
    fn the_template_holds_only_tables_an_older_version_knows() {
        let table: toml::Table = toml::from_str(TEMPLATE).unwrap();
        let known = [
            "default_tool",
            "default_account",
            "tmux",
            "status",
            "log",
            "inbox",
            "notify",
            "tui",
            "accounts",
            "tools",
            "keys",
        ];
        for key in table.keys() {
            assert!(
                known.contains(&key.as_str()),
                "unknown to older versions: {key}"
            );
        }
    }

    /// `text` with the comment signs of the block that starts at the
    /// commented header `header` removed, up to the next empty line.
    fn uncomment_block(text: &str, header: &str) -> String {
        let start = text
            .find(&format!("\n{header}\n"))
            .unwrap_or_else(|| panic!("no {header:?} in the text"))
            + 1;
        let end = text[start..]
            .find("\n\n")
            .map_or(text.len(), |i| start + i + 1);
        let block: String = text[start..end]
            .lines()
            .map(|l| {
                let l = l
                    .strip_prefix('#')
                    .unwrap_or_else(|| panic!("not a comment: {l:?}"));
                format!("{}\n", l.strip_prefix(' ').unwrap_or(l))
            })
            .collect();
        format!("{}{block}{}", &text[..start], &text[end..])
    }

    /// The commented blocks of the template do not rot: uncommented, each
    /// parses and gives what its comments say.
    #[test]
    fn the_commented_ssh_and_host_blocks_of_the_template_parse_when_uncommented() {
        let ssh = uncomment_block(TEMPLATE, "# [ssh]");
        assert!(ssh.contains("\n[ssh]\nbinary = \"ssh\""), "{ssh}");
        let c = Config::parse(&ssh).unwrap();
        assert_eq!(c.ssh, SshConfig::default());
        let host = uncomment_block(TEMPLATE, "# [hosts.nugget]");
        let c = Config::parse(&host).unwrap();
        let h = &c.hosts["nugget"];
        assert_eq!(h.destination("nugget"), "nugget");
        assert_eq!(
            h.groups,
            Some(HostGroups::List(vec!["herald".into(), String::new()]))
        );
        // both at once, as someone who starts from the template would
        let both = uncomment_block(&ssh, "# [hosts.nugget]");
        let c = Config::parse(&both).unwrap();
        assert_eq!(c.ssh, SshConfig::default());
        assert_eq!(c.hosts.len(), 1);
    }

    /// A writer waits while another holds the lock file (another process's
    /// writer; an end-to-end test holds it the same way) and writes once
    /// it is let go.
    #[test]
    fn a_writer_waits_while_the_lock_file_is_held_and_writes_after() {
        let dir = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let lock = data.path().join("config.lock");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, HOSTS_FILE).unwrap();
        let held = hold_lock_file(&lock);
        let writer = {
            let path = path.clone();
            let lock = lock.clone();
            std::thread::spawn(move || {
                // a long wait: under load the test must not run it out
                rewrite_config_waiting(&path, &lock, std::time::Duration::from_secs(120), |t| {
                    set_host_bin_text(t, "nugget", "~/bin/other")
                })
            })
        };
        // (a time-bound look: a writer that ignored the lock has had the
        // time to write by then)
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(!writer.is_finished());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), HOSTS_FILE);
        drop(held);
        writer.join().unwrap().unwrap();
        let c = Config::load(&path).unwrap();
        assert_eq!(c.hosts["nugget"].bin, "~/bin/other");
        assert_eq!(entries(dir.path()), ["config.toml"]);
    }

    /// Anybody who can read the config's directory can `flock` it (a
    /// shared lock is enough): neither kind held there delays a write.
    #[test]
    fn a_lock_held_on_the_configs_directory_does_not_hold_up_a_write() {
        use rustix::fs::{FlockOperation, flock};
        for kind in [
            FlockOperation::NonBlockingLockShared,
            FlockOperation::NonBlockingLockExclusive,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let data = tempfile::tempdir().unwrap();
            let lock = data.path().join("config.lock");
            let path = dir.path().join("config.toml");
            std::fs::write(&path, HOSTS_FILE).unwrap();
            let held = std::fs::File::open(dir.path()).unwrap();
            flock(&held, kind).unwrap();
            let start = std::time::Instant::now();
            rewrite_config_waiting(&path, &lock, std::time::Duration::from_secs(30), |t| {
                set_host_bin_text(t, "nugget", "~/bin/other")
            })
            .unwrap();
            // (far below the wait: a writer that waited for that lock is
            // not done before 30 s)
            assert!(
                start.elapsed() < std::time::Duration::from_secs(15),
                "{kind:?} held it up"
            );
            assert_eq!(entries(dir.path()), ["config.toml"]);
            assert_eq!(
                Config::load(&path).unwrap().hosts["nugget"].bin,
                "~/bin/other"
            );
            drop(held);
        }
    }

    /// A lock file held past the wait (a hung writer) does not hold an edit
    /// up for ever: it is written without the lock, as before.
    #[test]
    fn a_writer_writes_without_the_lock_file_once_the_wait_runs_out() {
        use rustix::fs::{FlockOperation, flock};
        let dir = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let lock = data.path().join("config.lock");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, HOSTS_FILE).unwrap();
        let held = hold_lock_file(&lock);
        rewrite_config_waiting(&path, &lock, std::time::Duration::from_millis(50), |t| {
            set_host_bin_text(t, "nugget", "~/bin/other")
        })
        .unwrap();
        assert_eq!(
            Config::load(&path).unwrap().hosts["nugget"].bin,
            "~/bin/other"
        );
        // the lock is still the holder's: the writer never took it
        let again = std::fs::File::open(&lock).unwrap();
        assert!(flock(&again, FlockOperation::NonBlockingLockExclusive).is_err());
        drop(held);
        flock(&again, FlockOperation::NonBlockingLockExclusive).unwrap();
    }

    /// The lock file is created where it is asked for, 0600, in a data
    /// directory that did not exist yet (created 0700, as `ensure_dirs`
    /// does: `host add` writes the config before anything creates it);
    /// the config's directory gains nothing. It stays after the write.
    #[test]
    fn the_lock_file_is_created_private_in_a_data_directory_made_for_it() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let lock = data.path().join("share/agent-swarm/config.lock");
        let path = dir.path().join("config.toml");
        add_host(&path, &lock, "nugget", &HostConfig::default()).unwrap();
        save_keys(&path, &lock, &[edit("quit", Some(&["Q"]))]).unwrap();
        let mode = |p: &Path| std::fs::symlink_metadata(p).unwrap().permissions().mode();
        assert!(std::fs::symlink_metadata(&lock).unwrap().is_file());
        assert_eq!(mode(&lock) & 0o777, 0o600);
        assert_eq!(mode(&data.path().join("share")) & 0o777, 0o700);
        assert_eq!(mode(&data.path().join("share/agent-swarm")) & 0o777, 0o700);
        assert_eq!(entries(dir.path()), ["config.toml"]);
        let c = Config::load(&path).unwrap();
        assert!(c.hosts.contains_key("nugget"));
        assert_eq!(c.keys.len(), 1);
    }

    /// A lock path that is a symbolic link (to a file, to nothing, to a
    /// directory) is not followed: the write goes on at once without the
    /// lock, and what the link points at is neither created nor changed.
    #[test]
    fn a_lock_file_that_is_a_link_is_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        std::fs::write(&file, "mine").unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        let gone = dir.path().join("gone");
        for (i, target) in [&file, &gone, &sub].into_iter().enumerate() {
            let lock = data.path().join(format!("config{i}.lock"));
            std::os::unix::fs::symlink(target, &lock).unwrap();
            let path = dir.path().join(format!("config{i}.toml"));
            let start = std::time::Instant::now();
            rewrite_config_waiting(&path, &lock, std::time::Duration::from_secs(30), |t| {
                edit_keys(t, &[edit("quit", Some(&["Q"]))])
            })
            .unwrap();
            assert!(
                start.elapsed() < std::time::Duration::from_secs(15),
                "{target:?}"
            );
            assert_eq!(Config::load(&path).unwrap().keys.len(), 1, "{target:?}");
            assert!(lock.is_symlink());
        }
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "mine");
        assert!(std::fs::symlink_metadata(&gone).is_err());
        assert!(entries(&sub).is_empty());
    }

    /// A lock file that cannot be had (its directory cannot be created:
    /// a file in the way, a read-only parent; it cannot be created in a
    /// read-only directory; it is a directory) does not stop the write.
    #[test]
    fn a_lock_file_that_cannot_be_created_does_not_stop_the_write() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        std::fs::write(data.path().join("file"), "").unwrap();
        let ro = data.path().join("ro");
        std::fs::create_dir(&ro).unwrap();
        std::fs::create_dir(data.path().join("isdir")).unwrap();
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o500)).unwrap();
        let locks = [
            data.path().join("file/config.lock"),
            ro.join("new/config.lock"),
            ro.join("config.lock"),
            data.path().join("isdir"),
        ];
        let results: Vec<_> = locks
            .iter()
            .enumerate()
            .map(|(i, lock)| {
                let path = dir.path().join(format!("config{i}.toml"));
                let r = save_keys(&path, lock, &[edit("quit", Some(&["Q"]))]);
                (r, path)
            })
            .collect();
        let left = entries(&ro);
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o700)).unwrap();
        for ((r, path), lock) in results.into_iter().zip(&locks) {
            assert!(r.is_ok(), "{lock:?}: {r:?}");
            assert_eq!(Config::load(&path).unwrap().keys.len(), 1, "{lock:?}");
        }
        assert!(left.is_empty(), "{left:?}");
    }

    /// A config given as a bare file name (in the current directory) takes
    /// the lock file too: a lock held on the current directory does not
    /// hold it up, and nothing is created there. (The edit changes
    /// nothing, so the test writes nothing into the current directory.)
    #[test]
    fn a_bare_file_name_takes_the_lock_file_not_the_current_directory() {
        use rustix::fs::{FlockOperation, flock};
        let data = tempfile::tempdir().unwrap();
        let lock = data.path().join("config.lock");
        let bare = Path::new("no-such-agent-swarm-config.toml");
        let held = std::fs::File::open(".").unwrap();
        flock(&held, FlockOperation::NonBlockingLockExclusive).unwrap();
        let start = std::time::Instant::now();
        rewrite_config_waiting(bare, &lock, std::time::Duration::from_secs(30), |t| {
            Ok(t.to_string())
        })
        .unwrap();
        assert!(start.elapsed() < std::time::Duration::from_secs(15));
        assert!(!bare.exists());
        assert_eq!(entries(data.path()), ["config.lock"]);
    }

    /// The same machines written in each layout a user may have chosen:
    /// nugget (ssh, groups), falcon (connect), uplink (bin), solo (only
    /// groups). Comments marked `keep` belong to nothing an edit below
    /// removes; those marked `gone` are on or inside nugget or solo.
    const HOST_LAYOUTS: [(&str, &str); 7] = [
        (
            "header tables",
            "# keep top\ndefault_tool = \"shell\"\n\n# keep about nugget\n[hosts.nugget]\n# gone inside nugget\nssh = \"n\"   # gone on ssh\ngroups = [\"a\"]\n\n[hosts.falcon]  # keep on falcon\nconnect = \"auto\"\n\n# keep about uplink\n[hosts.uplink]\nbin = \"x\"\n\n[hosts.solo]\ngroups = [\"s\"]   # gone on solo\n\n# keep about keys\n[keys]\nquit = \"Q\"  # keep on quit\n# keep end\n",
        ),
        (
            "an explicit [hosts] header",
            "# keep top\n[hosts]  # keep on hosts\n\n[hosts.nugget]\nssh = \"n\"\ngroups = [\"a\"]  # gone on groups\n\n[hosts.falcon]\nconnect = \"auto\"\n\n[hosts.uplink]\nbin = \"x\"\n# keep after uplink\n\n[hosts.solo]\ngroups = [\"s\"]\n\n[keys]\nquit = \"Q\"\n# keep end\n",
        ),
        (
            "dotted keys under [hosts]",
            "# keep top\n[hosts]\nnugget.ssh = \"n\"  # gone on ssh\nnugget.groups = [\"a\"]\n# keep about falcon\nfalcon.connect = \"auto\"\nuplink.bin = \"x\"   # keep on uplink\nsolo.groups = [\"s\"]\n\n# keep about keys\n[keys]\nquit = \"Q\"\n# keep end\n",
        ),
        (
            "dotted keys at the top",
            "# keep top\ndefault_tool = \"shell\"\nhosts.nugget.ssh = \"n\"\nhosts.nugget.groups = [\"a\"]  # gone on groups\n# keep about falcon\nhosts.falcon.connect = \"auto\"\nhosts.uplink.bin = \"x\"\nhosts.solo.groups = [\"s\"]\n\n# keep about keys\n[keys]\nquit = \"Q\"\n",
        ),
        (
            "inline tables under [hosts]",
            "[hosts]\n# keep about nugget\nnugget = { ssh = \"n\", groups = [\"a\"] }  # gone on nugget\nfalcon = { connect = \"auto\" }  # keep on falcon\nuplink = { bin = \"x\" }\nsolo = { groups = [\"s\"] }\n\n# keep about keys\n[keys]\nquit = \"Q\"\n# keep end\n",
        ),
        (
            "an inline [hosts] at the top",
            "# keep top\nhosts = { nugget = { ssh = \"n\", groups = [\"a\"] }, falcon = { connect = \"auto\" }, uplink = { bin = \"x\" }, solo = { groups = [\"s\"] } }  # keep on hosts\n\n[keys]\nquit = \"Q\"\n# keep end\n",
        ),
        (
            "headers and dotted keys mixed",
            "[hosts]\n# keep about falcon\nfalcon.connect = \"auto\"\nsolo.groups = [\"s\"]\n\n# keep about nugget\n[hosts.nugget]\nssh = \"n\"\ngroups = [\"a\"]\n\n[hosts.uplink]  # keep on uplink\nbin = \"x\"\n# keep end\n",
        ),
    ];

    /// One edit of the machines, on text, and what it does to them.
    type HostOp = (
        &'static str,
        fn(&str) -> std::result::Result<String, String>,
        fn(&mut BTreeMap<String, HostConfig>),
    );

    fn host_ops() -> Vec<HostOp> {
        vec![
            (
                "add",
                |t| {
                    add_host_text(
                        t,
                        "new",
                        &host(Some("me@new"), Some(HostGroups::List(vec!["g".into()]))),
                    )
                },
                |h| {
                    h.insert(
                        "new".into(),
                        host(Some("me@new"), Some(HostGroups::List(vec!["g".into()]))),
                    );
                },
            ),
            (
                "change a key",
                |t| set_host_groups_text(t, "nugget", Some(&HostGroups::All)),
                |h| h.get_mut("nugget").unwrap().groups = Some(HostGroups::All),
            ),
            (
                "add a key",
                |t| set_host_bin_text(t, "nugget", "~/b"),
                |h| h.get_mut("nugget").unwrap().bin = "~/b".into(),
            ),
            (
                "remove a key",
                |t| set_host_groups_text(t, "nugget", None),
                |h| h.get_mut("nugget").unwrap().groups = None,
            ),
            (
                "remove the last key",
                |t| set_host_groups_text(t, "solo", None),
                |h| h.get_mut("solo").unwrap().groups = None,
            ),
            (
                "remove a host",
                |t| remove_table_at(t, &["hosts", "nugget"]),
                |h| {
                    h.remove("nugget");
                },
            ),
            (
                "remove a one-key host",
                |t| remove_table_at(t, &["hosts", "solo"]),
                |h| {
                    h.remove("solo");
                },
            ),
        ]
    }

    /// Every edit of the machines in every layout: the result parses,
    /// holds exactly the expected machines and the rest of the config, and
    /// keeps each comment that belongs to nothing removed, once.
    #[test]
    fn host_edits_in_every_layout_keep_the_other_hosts_and_the_comments() {
        for (layout, text) in HOST_LAYOUTS {
            let before = Config::parse(text).unwrap_or_else(|e| panic!("{layout}: {e}"));
            assert_eq!(before.hosts.len(), 4, "{layout}");
            let keep: Vec<&str> = text
                .lines()
                .filter_map(|l| l.find("# keep").map(|i| &l[i..]))
                .collect();
            for (op, edit, expect) in host_ops() {
                let out = edit(text).unwrap_or_else(|e| panic!("{layout}, {op}: {e}"));
                let after =
                    Config::parse(&out).unwrap_or_else(|e| panic!("{layout}, {op}: {e}\n{out}"));
                let mut want = before.clone();
                expect(&mut want.hosts);
                assert_eq!(after, want, "{layout}, {op}:\n{out}");
                for c in &keep {
                    assert_eq!(out.matches(c).count(), 1, "{layout}, {op}: {c:?}\n{out}");
                }
                // a later edit of the result works the same way
                let again = remove_table_at(&out, &["hosts", "falcon"]).unwrap();
                let mut want = want.clone();
                want.hosts.remove("falcon");
                assert_eq!(
                    Config::parse(&again).unwrap(),
                    want,
                    "{layout}, {op}:\n{again}"
                );
            }
        }
    }

    /// The edges the parse test above leaves: `local` in capitals, a NUL
    /// in an `[ssh]` argument, the connect timeout one below its minimum,
    /// and the same refusals through `host add` (which checks the name
    /// before anything else and never writes a host that would not load).
    #[test]
    fn host_names_destinations_and_limits_are_refused_at_their_edges() {
        let e = Config::parse("[hosts.LOCAL]").unwrap_err();
        assert!(e.contains("reserved"), "{e}");
        let e = Config::parse("[ssh]\nargs = [\"-F\", \"/x\\u0000y\"]").unwrap_err();
        assert!(e.contains("NUL"), "{e}");
        let e = Config::parse("[ssh]\nconnect_timeout_ms = 499").unwrap_err();
        assert!(e.contains("connect_timeout_ms"), "{e}");
        Config::parse("[ssh]\nconnect_timeout_ms = 500").unwrap();
        let add = |name: &str, ssh: Option<&str>| add_host_text("", name, &host(ssh, None));
        add(&"a".repeat(32), None).unwrap();
        for (name, why) in [
            ("a".repeat(33), "too long"),
            ("LoCaL".into(), "reserved"),
            ("".into(), "must not be empty"),
            ("a b".into(), "letters, digits"),
            ("a\u{1}".into(), "letters, digits"),
        ] {
            let e = add(&name, None).unwrap_err();
            assert!(e.contains(why), "{name:?}: {e}");
        }
        for (dest, why) in [
            ("-oProxyCommand=x", "must not start with '-'"),
            (" nugget", "whitespace"),
            ("nugget\n", "whitespace"),
            ("nug\u{7f}get", "control"),
        ] {
            let e = add("h", Some(dest)).unwrap_err();
            assert!(e.contains(why), "{dest:?}: {e}");
        }
        // a host that exists is not added twice
        let one = add("h", None).unwrap();
        let e = add_host_text(&one, "h", &HostConfig::default()).unwrap_err();
        assert!(e.contains("already"), "{e}");
    }

    /// The table editors refuse what they cannot edit instead of
    /// panicking: no table named, a path through a value, and a file that
    /// does not parse.
    #[test]
    fn table_edits_refuse_an_empty_path_a_value_in_the_way_and_bad_text() {
        let set = [("bin".to_string(), Some(TableValue::Str("x".into())))];
        assert!(edit_table_at("", &[], &set).is_err());
        assert!(remove_table_at("[a]\n", &[]).is_err());
        let e = edit_table_at("hosts = 5\n", &["hosts", "n"], &set).unwrap_err();
        assert!(e.contains("[hosts] is not a table"), "{e}");
        let e = edit_table_at("[hosts]\nn = 5\n", &["hosts", "n"], &set).unwrap_err();
        assert!(e.contains("is not a table"), "{e}");
        assert!(edit_table_at("[hosts\n", &["hosts", "n"], &set).is_err());
        assert!(remove_table_at("[hosts\n", &["hosts", "n"]).is_err());
        // removing what is not there changes nothing
        let text = "# c\n[keys]\nquit = \"Q\"\n";
        assert_eq!(remove_table_at(text, &["hosts", "n"]).unwrap(), text);
        let none = [("bin".to_string(), None)];
        assert_eq!(edit_table_at(text, &["hosts", "n"], &none).unwrap(), text);
    }

    /// Removing a table at the top or three levels down: implicit parents
    /// left empty go with it, comments above it stay, an inline table at
    /// the top goes with its line.
    #[test]
    fn removing_tables_at_the_top_and_deep_down_keeps_the_rest() {
        let text = "x = 1\n\n# about keys\n[keys]\nquit = \"Q\"\n\n[tui]\ntheme = \"terminal\"\n";
        let out = remove_table_at(text, &["keys"]).unwrap();
        assert_eq!(out, "x = 1\n\n# about keys\n[tui]\ntheme = \"terminal\"\n");
        let text = "[a.b.c]\nx = 1\n\n[a.d]\ny = 2\n";
        let out = remove_table_at(text, &["a", "b", "c"]).unwrap();
        let t: toml::Table = toml::from_str(&out).unwrap();
        assert_eq!(
            t["a"].as_table().unwrap().keys().collect::<Vec<_>>(),
            ["d"],
            "{out}"
        );
        let text = "[a.b.c]\nx = 1\n";
        let out = remove_table_at(text, &["a", "b", "c"]).unwrap();
        assert!(
            toml::from_str::<toml::Table>(&out).unwrap().is_empty(),
            "{out:?}"
        );
        let text = "# about keys\nkeys = { quit = \"Q\" }\ny = 2\n";
        let out = remove_table_at(text, &["keys"]).unwrap();
        assert_eq!(out, "# about keys\ny = 2\n");
        // dotted three levels down: the emptied dotted parents go too
        let text = "a.b.c.x = 1\na.d = 2\n";
        let out = remove_table_at(text, &["a", "b", "c"]).unwrap();
        assert_eq!(out, "a.d = 2\n");
    }

    /// Every helper that edits the file, from several threads at once,
    /// each on its own keys: every change the lock promises to keep is
    /// kept (none of a writer's changes is lost to another's), and the
    /// file parses after each step.
    #[test]
    fn mixed_writers_at_the_same_time_keep_every_change() {
        const N: usize = 15;
        let dir = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        let lock = data.path().join("config.lock");
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "# mine\n[hosts.g]\nssh = \"g\"\n\n[hosts.b]\nbin = \"x\"\n",
        )
        .unwrap();
        type Step = Box<dyn Fn(&Path, &Path, usize) + Send>;
        let writers: Vec<Step> = vec![
            Box::new(|p, l, i| add_host(p, l, &format!("h{i}"), &HostConfig::default()).unwrap()),
            Box::new(|p, l, i| {
                add_host(p, l, &format!("r{i}"), &HostConfig::default()).unwrap();
                assert!(remove_host(p, l, &format!("r{i}")).unwrap());
            }),
            Box::new(|p, l, i| {
                let g = HostGroups::List(vec![format!("grp{i}")]);
                set_host_groups(p, l, "g", Some(&g)).unwrap();
            }),
            Box::new(|p, l, i| set_host_bin(p, l, "b", &format!("~/b{i}")).unwrap()),
            Box::new(|p, l, i| {
                save_keys(p, l, &[(format!("k{i}"), Some(vec!["x".into()]))]).unwrap()
            }),
            Box::new(|p, l, i| {
                let v = TableValue::Int(i64::try_from(i).unwrap() + 1);
                save_table(p, l, "notify", &[("volume".into(), Some(v))]).unwrap();
            }),
        ];
        let handles: Vec<_> = writers
            .into_iter()
            .map(|step| {
                let path = path.clone();
                let lock = lock.clone();
                std::thread::spawn(move || {
                    for i in 0..N {
                        step(&path, &lock, i);
                        Config::load(&path).unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let c = Config::parse(&text).unwrap();
        let mut want: Vec<String> = (0..N).map(|i| format!("h{i}")).collect();
        want.extend(["b".into(), "g".into()]);
        want.sort();
        assert_eq!(c.hosts.keys().cloned().collect::<Vec<_>>(), want, "{text}");
        assert_eq!(
            c.hosts["g"].groups,
            Some(HostGroups::List(vec![format!("grp{}", N - 1)]))
        );
        assert_eq!(c.hosts["g"].ssh.as_deref(), Some("g"));
        assert_eq!(c.hosts["b"].bin, format!("~/b{}", N - 1));
        assert_eq!(c.keys.len(), N, "{text}");
        assert_eq!(c.notify.volume, u32::try_from(N).unwrap());
        assert!(text.starts_with("# mine\n"), "{text}");
        assert_eq!(entries(dir.path()), ["config.toml"]);
    }
}
