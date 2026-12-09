//! clap definitions.

use std::ffi::OsString;
use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};

use crate::core::config::ConnectMode;

#[derive(Debug, Parser)]
#[command(
    name = "agent-swarm",
    version,
    about = "Terminal session manager for AI coding agents (Claude Code) and shells",
    long_about = "Terminal session manager for AI coding agents (Claude Code) and shells.\n\n\
        Sessions run on a dedicated tmux server (tmux -L agent-swarm). Claude status comes from \
        Claude Code hooks; shell status from one `tmux list-panes` call per status pass.\n\n\
        Run without a subcommand to open the TUI. With `-H <host>` before the subcommand, \
        the command runs on another machine ([hosts.<name>] in the config).",
    propagate_version = true
)]
pub struct Cli {
    /// Print machine-readable JSON (list-style and lookup commands).
    #[arg(long, global = true)]
    pub json: bool,

    /// TUI only: show just this group (new sessions default to it).
    #[arg(short = 'g', long = "group", value_name = "GROUP")]
    pub group: Option<String>,

    /// Run the command on another machine ([hosts.<name>]); put it before
    /// the subcommand: `agent-swarm -H nugget list`.
    #[arg(short = 'H', long = "host", value_name = "NAME")]
    pub host: Option<String>,

    #[command(subcommand)]
    pub command: Option<Cmd>,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// Register a new session (does not start it).
    Add(AddArgs),
    /// Add and start a session, optionally sending a first message.
    Launch(LaunchArgs),
    /// List sessions (runs one status pass first).
    #[command(visible_alias = "ls")]
    List(ListArgs),
    /// Session counts by status (runs one status pass first).
    Status(StatusArgs),
    /// Remove a session (kills its tmux session, deletes its runtime files).
    Rm {
        /// Session id, id prefix, title or group/title.
        target: String,
        /// Remove even if it is running.
        #[arg(short, long)]
        force: bool,
    },
    /// Rename a session.
    Rename {
        /// Session id, id prefix, title or group/title.
        target: String,
        /// New title.
        title: String,
    },
    /// Start, stop, attach, send to and inspect sessions.
    #[command(subcommand)]
    Session(SessionCmd),
    /// Manage groups.
    #[command(subcommand)]
    Group(GroupCmd),
    /// Child→parent events.
    #[command(subcommand)]
    Inbox(InboxCmd),
    /// Import sessions from another session manager.
    #[command(subcommand)]
    Import(ImportCmd),
    /// Show or create the config file.
    #[command(subcommand)]
    Config(ConfigCmd),
    /// Sounds and desktop notifications when a session finishes, needs
    /// input or fails ([notify] in the config; `N` in the TUI).
    #[command(subcommand)]
    Notify(NotifyCmd),
    /// Other machines ([hosts.<name>]): add, list, check, connect; run a
    /// command on one with `agent-swarm -H <name> <command>`.
    #[command(subcommand)]
    Host(HostCmd),
    /// Claude Code hook entry point (reads the hook JSON on stdin; always exits 0).
    #[command(hide = true)]
    Hook {
        /// Hook event name (e.g. SessionStart, Stop).
        event: String,
        /// agent-swarm session id (defaults to $AGENT_SWARM_SESSION_ID).
        #[arg(long)]
        session: Option<String>,
        /// Launch generation; hooks from older launches are ignored.
        #[arg(long = "gen", value_name = "N")]
        hook_gen: Option<i64>,
        /// Data directory holding agent-swarm.db.
        #[arg(long)]
        data_dir: Option<PathBuf>,
    },
    /// Machine-readable interface for another agent-swarm (over SSH).
    #[command(subcommand, hide = true)]
    Api(ApiCmd),
    /// Restart sessions that were running before the tmux server exited or
    /// the host rebooted (one attempt each, sequentially; never automatic).
    Recover(RecoverArgs),
    /// Delete orphaned runtime files, tmux sessions and paste buffers.
    Gc {
        /// Only report what would be removed.
        #[arg(long)]
        dry_run: bool,
    },
    /// Check tmux, database, config, orphans and show timing aggregates.
    Doctor {
        /// Clear the stored timing aggregates afterwards.
        #[arg(long)]
        reset_perf: bool,
    },
    /// Print the version.
    Version,
    /// Print a shell completion script.
    Completion {
        /// Shell to generate completions for.
        shell: clap_complete::Shell,
    },
}

#[derive(Debug, Clone, Args)]
pub struct AddArgs {
    /// Working directory of the session.
    pub path: PathBuf,
    /// Title (defaults to the directory name).
    #[arg(short, long)]
    pub title: Option<String>,
    /// Group (created if missing).
    #[arg(short, long)]
    pub group: Option<String>,
    /// Tool: claude, shell or a [tools.<name>] entry (default: config default_tool).
    #[arg(short = 'c', long = "tool", value_name = "TOOL")]
    pub tool: Option<String>,
    /// Account ([accounts.<name>]) for claude sessions.
    #[arg(long)]
    pub account: Option<String>,
    /// Parent session (id, id prefix, title or group/title). Defaults to the current session.
    #[arg(long, conflicts_with = "no_parent")]
    pub parent: Option<String>,
    /// Do not link to the current session as parent.
    #[arg(long)]
    pub no_parent: bool,
}

#[derive(Debug, Clone, Args)]
pub struct LaunchArgs {
    #[command(flatten)]
    pub add: AddArgs,
    /// First message to send once the session is ready (may start with
    /// `-`, e.g. a markdown list).
    #[arg(
        short,
        long,
        conflicts_with = "message_file",
        allow_hyphen_values = true
    )]
    pub message: Option<String>,
    /// Read the first message from a file ('-' for stdin).
    #[arg(long, value_name = "FILE")]
    pub message_file: Option<PathBuf>,
    /// Seconds to wait for the session to become ready before sending.
    #[arg(long, default_value_t = 30)]
    pub wait_secs: u64,
}

#[derive(Debug, Clone, Args)]
pub struct ListArgs {
    /// Include archived sessions.
    #[arg(short, long, conflicts_with = "archived")]
    pub all: bool,
    /// Only archived sessions.
    #[arg(long)]
    pub archived: bool,
    /// Only sessions in this group.
    #[arg(short, long)]
    pub group: Option<String>,
    /// Do not run a status pass first (show stored statuses).
    #[arg(long)]
    pub no_refresh: bool,
}

#[derive(Debug, Clone, Args)]
pub struct RecoverArgs {
    /// Only show what would be restarted.
    #[arg(long)]
    pub dry_run: bool,
    /// Do not ask for confirmation.
    #[arg(short = 'y', long)]
    pub yes: bool,
    /// Only sessions in this group (repeatable; "" is the ungrouped
    /// sessions).
    #[arg(short, long)]
    pub group: Vec<String>,
    /// Restart at most this many sessions.
    #[arg(short = 'n', long)]
    pub limit: Option<usize>,
    /// Pause between two starts (e.g. 2s, 500ms).
    #[arg(long, default_value = "2s", value_parser = parse_spacing)]
    pub spacing: std::time::Duration,
    /// How long to wait for each restarted session to come up (e.g. 10s).
    #[arg(long, default_value = "10s", value_parser = parse_spacing, hide = true)]
    pub verify: std::time::Duration,
}

fn parse_spacing(s: &str) -> Result<std::time::Duration, String> {
    crate::core::util::parse_duration(s)
}

#[derive(Debug, Clone, Args)]
pub struct StatusArgs {
    /// Do not run a status pass first.
    #[arg(long)]
    pub no_refresh: bool,
}

#[derive(Debug, Subcommand)]
pub enum SessionCmd {
    /// Start a stopped session (claude resumes its conversation).
    Start { target: String },
    /// Stop a session (kills its tmux session).
    Stop { target: String },
    /// Stop and start again.
    Restart { target: String },
    /// Fork a Claude session: a new session whose conversation starts as a
    /// copy of this one's (`claude --resume <id> --fork-session`); started
    /// unless --no-start.
    Fork {
        target: String,
        /// Title (default: `<title>-fork`, `-fork-2`, ... if taken in the group).
        #[arg(short, long)]
        title: Option<String>,
        /// Group (default: the source's; "" for ungrouped).
        #[arg(short, long)]
        group: Option<String>,
        /// Create it, but do not start it.
        #[arg(long)]
        no_start: bool,
    },
    /// Attach this terminal (starts the session first if needed).
    Attach {
        target: String,
        /// Fail instead of starting a stopped session.
        #[arg(long)]
        no_start: bool,
    },
    /// Type a message into a session and press Enter.
    Send {
        target: String,
        /// The message (or use --message-file). It may start with `-` (a
        /// markdown list).
        #[arg(allow_hyphen_values = true)]
        message: Option<String>,
        /// Read the message from a file ('-' for stdin).
        #[arg(long, value_name = "FILE", conflicts_with = "message")]
        message_file: Option<PathBuf>,
        /// Paste without pressing Enter.
        #[arg(long)]
        no_enter: bool,
        /// Do not prefix `[agent-swarm from:<id>]` when sent from inside a session.
        #[arg(long)]
        raw: bool,
    },
    /// Print the last lines of a session's pane.
    Output {
        target: String,
        /// Number of lines.
        #[arg(short = 'n', long, default_value_t = 50)]
        lines: usize,
        /// Keep colour/escape sequences.
        #[arg(long)]
        escapes: bool,
    },
    /// Show one session.
    Show { target: String },
    /// Show the session this command runs inside.
    Current,
    /// List child sessions (default: of the current session).
    Children { target: Option<String> },
    /// Mark a finished turn as seen (waiting → idle).
    Ack { target: String },
    /// Hide a session from list/status and status passes (it can't be started until unarchived).
    Archive {
        target: String,
        /// Stop the session first if it is running.
        #[arg(long)]
        stop: bool,
    },
    /// Undo `session archive`.
    Unarchive { target: String },
}

#[derive(Debug, Subcommand)]
pub enum ApiCmd {
    /// One status pass, printed as one line: `@agent-swarm-api@ ` and
    /// compact JSON (what another machine shows of this one).
    Snapshot {
        /// A group whose sessions are included (repeatable; "" is the
        /// ungrouped sessions).
        #[arg(long = "group", value_name = "NAME", allow_hyphen_values = true)]
        groups: Vec<String>,
        /// Include every group.
        #[arg(long, conflicts_with = "groups")]
        all_groups: bool,
    },
    /// Answer calls from another machine's agent-swarm on stdin and
    /// stdout until stdin ends (one line each way per call; started by
    /// that machine over its SSH connection, never by hand).
    Serve {
        /// The program each call runs: this agent-swarm as the other
        /// machine names it (`[hosts.<name>] bin` there; a link or a
        /// wrapper script stays in use). Default: this binary's own path.
        #[arg(long = "self", value_name = "PATH")]
        own: Option<std::path::PathBuf>,
    },
    /// Wait at a terminal for one line, a session's id, and attach to that
    /// session (started ahead of time by another machine's TUI, so that
    /// opening a session there does not wait for a login shell).
    Standby,
}

/// What `-H` needs before the subcommand: the top-level options, and
/// everything from the subcommand on taken verbatim (it is the other
/// machine's agent-swarm that parses it).
#[derive(Debug, Parser)]
#[command(
    name = "agent-swarm",
    disable_help_flag = true,
    disable_version_flag = true
)]
pub struct PreCli {
    #[arg(long)]
    pub json: bool,
    #[arg(short = 'g', long = "group")]
    pub group: Option<String>,
    #[arg(short = 'H', long = "host")]
    pub host: Option<String>,
    /// (passed along: the other machine prints its help)
    #[arg(short = 'h', long = "help")]
    pub help: bool,
    /// (passed along: the other machine prints its version)
    #[arg(short = 'V', long = "version")]
    pub version: bool,
    /// Not `allow_hyphen_values`: that would take `-Hnugget` or `-gwork`
    /// for the start of the rest.
    #[arg(trailing_var_arg = true)]
    pub rest: Vec<OsString>,
}

#[derive(Debug, Subcommand)]
pub enum HostCmd {
    /// Add another machine ([hosts.<name>] in the config; no network).
    Add(HostAddArgs),
    /// Set up a machine from start to end, asking at each step: its entry,
    /// the host key, a key login, the connection, tmux and Claude Code
    /// there, agent-swarm there (installed when missing), the groups shown
    /// here, then a check. Run it again to finish or repair a setup.
    Setup(HostSetupArgs),

    /// Remove a machine: disconnect, remove its entry and its cached
    /// snapshot.
    Rm { name: String },
    /// Give a machine another name here: its entry, its cached snapshot
    /// and the TUI's folds of it go to the new name (its connection is
    /// closed first). Its sessions and groups there do not change.
    Rename { old: String, new: String },
    /// The machines: destination, connected or not (a local check), the
    /// groups shown here.
    List,
    /// Reach machines (all without a name) and report what is there and
    /// what is wrong. Exit 1 if a check fails.
    Check { names: Vec<String> },
    /// Open the shared connection(s), one at a time, and keep them in use
    /// until Ctrl-C; then close the ones opened here.
    Connect(HostConnectArgs),
    /// Close the shared connection(s) now.
    Disconnect {
        #[arg(required_unless_present = "all")]
        names: Vec<String>,
        /// Every configured machine.
        #[arg(long, conflicts_with = "names")]
        all: bool,
    },
    /// A machine's groups with counts and which are shown here; with
    /// options, change which are shown.
    Groups(HostGroupsArgs),
    /// Put agent-swarm on a machine over its shared connection: written
    /// next to `bin` there, checked to run, then renamed over it.
    Install(HostInstallArgs),
    /// Replace agent-swarm on machines where it is installed (others are
    /// skipped), one after the other.
    Update(HostUpdateArgs),
}

#[derive(Debug, Clone, Args)]
pub struct HostInstallArgs {
    pub name: String,
    /// The file to send, or a directory holding the release files
    /// (`agent-swarm-<target>`); default: this program, when that machine
    /// is the same kind.
    #[arg(long, value_name = "PATH")]
    pub from: Option<PathBuf>,
}

#[derive(Debug, Clone, Args)]
pub struct HostUpdateArgs {
    #[arg(required_unless_present = "all")]
    pub names: Vec<String>,
    /// Every configured machine.
    #[arg(long, conflicts_with = "names")]
    pub all: bool,
    /// The file to send, or a directory holding the release files
    /// (`agent-swarm-<target>`); default: this program, where that
    /// machine is the same kind.
    #[arg(long, value_name = "PATH")]
    pub from: Option<PathBuf>,
}

#[derive(Debug, Clone, Args)]
pub struct HostAddArgs {
    /// Name here: letters, digits, '-' and '_' (at most 32).
    pub name: String,
    /// SSH destination: an ssh alias or user@host (default: the name).
    #[arg(long, value_name = "DEST")]
    pub ssh: Option<String>,
    /// agent-swarm on that machine: a name on its PATH or a path (`~/`
    /// allowed; quote it).
    #[arg(long, value_name = "PATH")]
    pub bin: Option<String>,
    /// A group of that machine shown here (repeatable; "" is its
    /// ungrouped sessions).
    #[arg(long = "group", value_name = "GROUP")]
    pub groups: Vec<String>,
    /// Show every group of that machine, also those created later.
    #[arg(long, conflicts_with = "groups")]
    pub all_groups: bool,
    /// auto: the TUI connects when it starts.
    #[arg(long, value_name = "auto|manual", value_parser = parse_connect_mode)]
    pub connect: Option<ConnectMode>,
}

fn parse_connect_mode(s: &str) -> Result<ConnectMode, String> {
    match s {
        "auto" => Ok(ConnectMode::Auto),
        "manual" => Ok(ConnectMode::Manual),
        _ => Err(format!("expected auto or manual, found '{s}'")),
    }
}

#[derive(Debug, Clone, Args)]
pub struct HostSetupArgs {
    /// Name here: letters, digits, '-' and '_' (at most 32); asked when
    /// missing. An existing machine is set up further.
    pub name: Option<String>,
    /// SSH destination: an ssh alias or user@host (asked when missing;
    /// default: the name).
    #[arg(long, value_name = "DEST")]
    pub ssh: Option<String>,
    /// agent-swarm on that machine: a name on its PATH or a path (`~/`
    /// allowed; quote it).
    #[arg(long, value_name = "PATH")]
    pub bin: Option<String>,
    /// What to install there when it has no agent-swarm (as `host install
    /// --from`).
    #[arg(long, value_name = "PATH")]
    pub from: Option<PathBuf>,
    /// The public key to put there when a key login does not work yet
    /// (default: ~/.ssh/id_ed25519.pub, id_ecdsa.pub or id_rsa.pub).
    #[arg(long, value_name = "FILE")]
    pub key: Option<PathBuf>,
    /// A group of that machine shown here (repeatable; "" is its
    /// ungrouped sessions).
    #[arg(long = "group", value_name = "GROUP")]
    pub groups: Vec<String>,
    /// Show every group of that machine, also those created later.
    #[arg(long, conflicts_with = "groups")]
    pub all_groups: bool,
    /// auto: the TUI connects when it starts.
    #[arg(long, value_name = "auto|manual", value_parser = parse_connect_mode)]
    pub connect: Option<ConnectMode>,
    /// Take the default answer to every question (logins still ask).
    #[arg(long, short = 'y')]
    pub yes: bool,
}

#[derive(Debug, Clone, Args)]
pub struct HostConnectArgs {
    #[arg(required_unless_present = "all")]
    pub names: Vec<String>,
    /// Every configured machine.
    #[arg(long, conflicts_with = "names")]
    pub all: bool,
    /// Open them and return at once; each closes by itself after [ssh]
    /// idle_exit_s without use.
    #[arg(long)]
    pub no_hold: bool,
}

#[derive(Debug, Clone, Args)]
pub struct HostGroupsArgs {
    pub name: String,
    /// Show exactly these groups (repeatable; "" is the ungrouped
    /// sessions).
    #[arg(long = "group", value_name = "GROUP")]
    pub groups: Vec<String>,
    /// Show every group, also those created later.
    #[arg(long, conflicts_with_all = ["groups", "add"])]
    pub all_groups: bool,
    /// Also show this group (repeatable).
    #[arg(long, value_name = "GROUP")]
    pub add: Vec<String>,
    /// No longer show this group (repeatable).
    #[arg(long, value_name = "GROUP")]
    pub remove: Vec<String>,
}

#[derive(Debug, Subcommand)]
pub enum ImportCmd {
    /// Import agent-deck sessions (read-only on agent-deck's side; imported
    /// sessions are created stopped and never started by the import).
    AgentDeck(ImportAgentDeckArgs),
}

#[derive(Debug, Clone, Args)]
pub struct ImportAgentDeckArgs {
    /// agent-deck data directory (default: ~/.local/share/agent-deck) or a state.db file.
    #[arg(long, value_name = "DIR|FILE")]
    pub from: Option<PathBuf>,
    /// agent-deck profile (data directory profiles/<name>/state.db).
    #[arg(long, default_value = "default")]
    pub profile: String,
    /// agent-deck config.toml with account profiles (default: ~/.config/agent-deck/config.toml).
    #[arg(long, value_name = "FILE")]
    pub deck_config: Option<PathBuf>,
    /// Show what would be imported; write nothing.
    #[arg(long)]
    pub dry_run: bool,
    /// Also import sessions archived in agent-deck (they stay archived).
    #[arg(long)]
    pub include_archived: bool,
    /// Only print suggested [accounts.<name>] TOML for agent-deck's account profiles.
    #[arg(long)]
    pub accounts_only: bool,
    /// Give up if agent-deck's database stays locked this long.
    #[arg(long, value_name = "MS", default_value_t = 3000)]
    pub busy_timeout_ms: u64,
}

#[derive(Debug, Subcommand)]
pub enum GroupCmd {
    /// List groups with session counts.
    List,
    /// Create a group.
    Add { name: String },
    /// Delete a group (its sessions become ungrouped; refused if that would
    /// give two ungrouped sessions the same title).
    Rm { name: String },
    /// Rename a group (its sessions follow; refused if the new name is
    /// already a group). An empty name ("") stands for the ungrouped
    /// sessions: they all move into the new group.
    #[command(visible_alias = "mv")]
    Rename { name: String, new_name: String },
    /// Move a session into a group (omit the group to ungroup).
    Move {
        target: String,
        group: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum InboxCmd {
    /// Print and delete pending events (default: the current session's).
    Drain { target: Option<String> },
    /// Print pending events without deleting them.
    Peek { target: Option<String> },
}

#[derive(Debug, Subcommand)]
pub enum ConfigCmd {
    /// Print the config file path.
    Path,
    /// Print the effective config.
    Show,
    /// Write a commented starter config.
    Init {
        /// Overwrite an existing file.
        #[arg(long)]
        force: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum NotifyCmd {
    /// List the sounds [notify] sound and input_sound can name.
    Sounds,
    /// Play a sound: a name from `notify sounds`, or a sound file.
    Play {
        /// Sound name or file (default: [notify] sound).
        #[arg(allow_hyphen_values = true)]
        sound: Option<String>,
    },
    /// Show a notification the way [notify] is set up (whatever `events`
    /// and `when_attached` say).
    Test {
        /// done, input or error.
        #[arg(long, default_value = "done", value_parser = parse_event)]
        event: crate::core::notify::NotifyEvent,
    },
    /// Deliver one notification (started by the hooks).
    #[command(hide = true)]
    Deliver {
        #[arg(long, value_parser = parse_event)]
        event: crate::core::notify::NotifyEvent,
        /// agent-swarm session id.
        #[arg(long)]
        session: String,
        /// `group/title`.
        #[arg(long, allow_hyphen_values = true)]
        name: String,
        /// tmux session name (to tell whether a terminal is attached).
        #[arg(long)]
        tmux: Option<String>,
        /// What finished or what is asked.
        #[arg(long, default_value = "", allow_hyphen_values = true)]
        text: String,
    },
}

fn parse_event(s: &str) -> Result<crate::core::notify::NotifyEvent, String> {
    crate::core::notify::NotifyEvent::parse(s)
        .ok_or_else(|| format!("unknown event '{s}' (expected done, input or error)"))
}
