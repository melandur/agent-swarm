//! Pure TUI state and the reducer: `update(msg) -> Vec<Effect>`.
//!
//! Nothing here performs IO. The runtime feeds in [`Msg`]s (keys, status
//! passes, preview captures, action results, timer ticks) and executes the
//! returned [`Effect`]s (start a session on the action worker, capture a
//! pane on the preview worker, attach, quit). Time is injected via [`Now`]
//! so every timer is testable.

use std::collections::{HashMap, HashSet};
use std::ops::{Deref, DerefMut};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind};
use ratatui::layout::Rect;
use ratatui::text::Line;

use crate::core::api::{GroupSelection, Snapshot};
use crate::core::config::{Config, KeyEdit, NotifyConfig, TableEdit, TableValue};
use crate::core::death::DeathRecord;
use crate::core::hosts::{HostCmd, HostEvent, HostEventKind};
use crate::core::model::{Group, Session, Status};
use crate::core::notify::NotifyEvent;
use crate::core::recover::RecoverSummary;
use crate::core::tmux::{PaneInfo, TmuxSnapshot};
use crate::tui::clipboard::Via;
use crate::tui::input::TextInput;
use crate::tui::keys::{self, Cmd, Key, Keymap, Scope, ScreenCmd};
use crate::tui::layout;
use crate::tui::rows::{self, Row, RowKey};
use crate::tui::theme::{self, Theme};
pub use crate::tui::world::{HostId, Link, SessionKey, World};

mod hosts;
mod remote;
pub use hosts::{
    GroupPicker, PickerLine, REMOTE_PREVIEW_GAP, command_on, needs_terminal, parse_view,
    unarchive_command, view_key,
};
pub use remote::{Choices, MachineField};

/// Delay between the selection settling and the first capture.
pub const PREVIEW_DEBOUNCE: Duration = Duration::from_millis(100);
/// Refresh period of the preview while the session produces output.
pub const PREVIEW_REFRESH: Duration = Duration::from_millis(500);
/// A pane with activity this recent keeps being refreshed every
/// [`PREVIEW_REFRESH`]; quieter panes only on a changed activity stamp.
pub const PREVIEW_ACTIVE_MS: i64 = 5_000;
/// A capture that never answered is forgotten after this.
const PREVIEW_IN_FLIGHT_TIMEOUT: Duration = Duration::from_secs(20);
const PREVIEW_CACHE_MAX: usize = 64;
const FLASH_INFO: Duration = Duration::from_secs(4);
const FLASH_ERROR: Duration = Duration::from_secs(10);
/// Rows PgUp/PgDn move on the keybinding screen.
const KEYS_PAGE: usize = 10;

pub use crate::core::util::format_seconds as seconds;

/// " on nugget" for another machine's session or group, nothing for this
/// machine's: added to the texts that name one, so that with the same
/// names on two machines the user sees which one is meant.
pub fn on_machine(host: &HostId) -> String {
    match host {
        HostId::Local => String::new(),
        h @ HostId::Remote(_) => format!(" on {h}"),
    }
}

fn on_off(label: &str, on: bool) -> String {
    format!("{label}: {}", if on { "on" } else { "off" })
}

/// Status filter cycle (Tab / Shift-Tab).
pub const STATUS_CYCLE: [Option<Status>; 7] = [
    None,
    Some(Status::Waiting),
    Some(Status::Running),
    Some(Status::Idle),
    Some(Status::Starting),
    Some(Status::Error),
    Some(Status::Stopped),
];

/// Monotonic time for timers plus wall-clock milliseconds for ages.
#[derive(Debug, Clone, Copy)]
pub struct Now {
    pub mono: Instant,
    pub wall_ms: i64,
}

impl Now {
    pub fn current() -> Now {
        Now {
            mono: Instant::now(),
            wall_ms: crate::core::util::now_ms(),
        }
    }
}

/// Static facts from the config, for dialogs and hints.
#[derive(Debug, Clone, Default)]
pub struct Settings {
    pub tools: Vec<String>,
    pub default_tool: String,
    pub accounts: Vec<String>,
    pub default_account: Option<String>,
    pub home: Option<PathBuf>,
    /// Working directory of the TUI (default path for new sessions).
    pub cwd: Option<String>,
    pub detach_key: String,
    /// `-g/--group`: only this group is shown; new sessions default to it.
    pub scope_group: Option<String>,
    /// What this machine is called in the list (`[tui] machine_name`).
    pub machine_name: String,
    /// `NO_COLOR` is set: draw without colours (modifiers stay).
    pub no_color: bool,
    /// The colours, from `[tui] theme` and the terminal (see
    /// [`theme::choose`]).
    pub theme: Theme,
    /// `[notify]` as the config file had it when the TUI started.
    pub notify: NotifyConfig,
    /// The sound names `[notify] sound` can take (see
    /// [`crate::core::notify::list_sounds`]).
    pub sounds: Vec<String>,
}

impl Settings {
    pub fn from_config(config: &Config) -> Settings {
        let theme = theme::choose_from_env(&config.tui.theme);
        if let Some(p) = &theme.problem {
            log::warn!("{p}");
        }
        let mut tools = vec!["claude".to_string(), "shell".to_string()];
        tools.extend(
            config
                .tools
                .keys()
                .filter(|k| k.as_str() != "claude" && k.as_str() != "shell")
                .cloned(),
        );
        Settings {
            tools,
            default_tool: config.default_tool.clone(),
            accounts: config.accounts.keys().cloned().collect(),
            default_account: config.default_account.clone(),
            home: crate::core::util::home_dir(),
            cwd: std::env::current_dir()
                .ok()
                .map(|p| p.to_string_lossy().into_owned()),
            detach_key: config.tmux.detach_key.clone(),
            scope_group: None,
            machine_name: config.machine_name().to_string(),
            no_color: crate::core::util::no_color(),
            theme: theme.theme,
            notify: config.notify.clone(),
            sounds: Vec::new(),
        }
    }
}

// ----- messages and effects ------------------------------------------------

/// Result of one status pass, as sent by the status worker. Its machine
/// is the message's: [`Msg::Status`] for this one, [`Msg::Host`] for
/// another.
#[derive(Debug, Clone, Default)]
pub struct StatusUpdate {
    /// `None` when the pass failed (keep showing the previous list).
    pub sessions: Option<Vec<Session>>,
    pub groups: Option<Vec<Group>>,
    /// `None` when tmux failed (statuses were left as stored).
    pub snapshot: Option<TmuxSnapshot>,
    pub tmux_error: Option<String>,
    /// The pass itself failed (database error, ...).
    pub error: Option<String>,
    pub elapsed: Duration,
    /// The newest death record of each session (no tails).
    pub deaths: Option<HashMap<String, DeathRecord>>,
    /// What `recover` would restart (the banner).
    pub recover: Option<RecoverSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreviewError {
    /// No tmux session (or no server).
    NotRunning,
    Failed(String),
}

/// A capture of a session's pane. Its machine is the message's:
/// [`Msg::Preview`] for this one, [`Msg::Host`] for another.
#[derive(Debug, Clone)]
pub struct PreviewUpdate {
    pub id: String,
    pub result: Result<Vec<Line<'static>>, PreviewError>,
    /// The pane activity stamp (unix seconds) the request was made for.
    pub activity: i64,
    /// Wall-clock ms taken just *before* capturing.
    pub captured_at_ms: i64,
    /// Number of lines requested.
    pub lines: usize,
    /// The lines were recorded when the session ended (it is not running).
    pub recorded: bool,
}

/// A new-session request (converted to [`crate::core::NewSession`] by the
/// action worker).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddRequest {
    pub path: String,
    pub title: Option<String>,
    pub group: Option<String>,
    pub tool: String,
    pub account: Option<String>,
    pub start: bool,
    /// Parent session id (a child created with `c`).
    pub parent: Option<String>,
}

/// A fork request (converted to [`crate::core::ForkOptions`] by the action
/// worker).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForkRequest {
    /// The session forked.
    pub source: String,
    /// `None`: the default (`<title>-fork`, de-duplicated in the group).
    pub title: Option<String>,
    /// `None`: the source's group; `Some(None)`: ungrouped.
    pub group: Option<Option<String>>,
    pub start: bool,
}

/// Mutating operations, run off the UI thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Start(String),
    Stop(String),
    Restart(String),
    Delete(String),
    Ack(String),
    Rename {
        id: String,
        title: String,
    },
    Move {
        id: String,
        group: Option<String>,
    },
    Add(AddRequest),
    /// Fork a session (`f`, or the `F` dialog).
    Fork(ForkRequest),
    /// Start, then attach once started.
    StartThenAttach(String),
    /// Persist a group's collapsed flag (no message on success).
    SetCollapsed {
        group: String,
        collapsed: bool,
    },
    /// Delete a group; its sessions become ungrouped.
    DeleteGroup(String),
    /// Rename a group; its sessions follow. `from: None`: the ungrouped
    /// sessions all move into the new group `to`.
    RenameGroup {
        from: Option<String>,
        to: String,
    },
    /// `agent-swarm recover` (optionally for one group).
    Recover {
        group: Option<String>,
    },
}

/// An [`Action`] for one machine: every id and group name in it is one of
/// `host`'s. This machine's action worker runs this machine's; each other
/// machine has an action worker of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionRequest {
    pub req: u64,
    pub host: HostId,
    pub action: Action,
    /// The groups of `host` shown here when the request was made (another
    /// machine's recover stays within them); [`GroupSelection::All`] for
    /// this machine and a machine without a link.
    pub shown: GroupSelection,
}

/// What a successful action wants the UI to do.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActionOk {
    pub message: Option<String>,
    /// Show `message` as a warning (partial success).
    pub warning: bool,
    /// Select this session once it appears in the list.
    pub select: Option<String>,
    /// Attach to this session now.
    pub attach: Option<String>,
}

/// Why an action failed, and whether it may have been carried out anyway.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionFailed {
    pub message: String,
    /// The failure does not prove that nothing was done (a call cut off,
    /// a session that may have been created before the start failed): it
    /// must not be sent again as if it had not happened.
    pub maybe_done: bool,
}

impl ActionFailed {
    /// Refused or failed before anything was done.
    pub fn not_done(message: impl Into<String>) -> Self {
        ActionFailed {
            message: message.into(),
            maybe_done: false,
        }
    }

    /// Failed, but may have been carried out (in part) all the same.
    pub fn maybe_done(message: impl Into<String>) -> Self {
        ActionFailed {
            message: message.into(),
            maybe_done: true,
        }
    }
}

impl std::fmt::Display for ActionFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

// (tests only: production code names the case of every failure)
#[cfg(test)]
impl From<&str> for ActionFailed {
    fn from(m: &str) -> Self {
        ActionFailed::not_done(m)
    }
}

#[cfg(test)]
impl From<String> for ActionFailed {
    fn from(m: String) -> Self {
        ActionFailed::not_done(m)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionOutcome {
    pub req: u64,
    pub result: Result<ActionOk, ActionFailed>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureRequest {
    /// The machine of the session (the preview worker captures only this
    /// machine's panes so far).
    pub host: HostId,
    pub id: String,
    pub tmux_session: String,
    pub lines: usize,
    pub activity: i64,
}

/// A message about one machine's sessions. For this machine they come as
/// [`Msg::Status`], [`Msg::Preview`] and [`Msg::AttachDone`]; for another
/// one wrapped in [`Msg::Host`] with its [`HostId`].
#[derive(Debug)]
pub enum HostMsg {
    Status(Box<StatusUpdate>),
    Preview(Box<PreviewUpdate>),
    AttachDone {
        id: String,
        result: Result<(), String>,
    },
    /// What the machine's worker ([`crate::core::hosts`]) reports: its
    /// state, a snapshot, its cache, a failure.
    Event(Box<HostEventKind>),
}

#[derive(Debug)]
pub enum Msg {
    Key(KeyEvent),
    Paste(String),
    Resize(u16, u16),
    Status(Box<StatusUpdate>),
    Preview(Box<PreviewUpdate>),
    ActionDone(ActionOutcome),
    AttachDone {
        id: String,
        result: Result<(), String>,
    },
    /// A status pass, capture or attach of the machine named (another one
    /// than this; [`HostId::Local`] is taken as this one too). Built with
    /// [`Msg::status`], [`Msg::preview`] and [`Msg::attach_done`].
    Host(HostId, HostMsg),
    /// A worker thread panicked or stopped.
    WorkerDied(String),
    /// A timer deadline passed (see [`App::next_deadline`]).
    Tick,
    /// SIGTERM, SIGHUP or SIGINT arrived: quit (restoring the terminal).
    Signal(i32),
    /// The machines of `[hosts]` in the config file are no longer the ones
    /// shown (one was added, removed or changed): start over with the file
    /// as it is now ([`Effect::Reload`]), once nothing is in the way.
    ConfigChanged,
    /// Progress of a long action (recover), shown in the status line.
    Progress(String),
    /// The result of an [`Effect::SaveKeys`]: where it was saved, or why
    /// not.
    KeysSaved {
        edits: Vec<KeyEdit>,
        result: Result<String, String>,
    },
    /// The result of an [`Effect::SaveNotify`].
    NotifySaved {
        edits: Vec<TableEdit>,
        result: Result<String, String>,
    },
    /// The result of a [`HostEffect::SaveGroups`]: where it was saved, or
    /// why not.
    HostGroupsSaved {
        req: u64,
        host: String,
        groups: GroupSelection,
        result: Result<String, String>,
    },
    /// What an [`Effect::PlaySound`] or [`Effect::TestNotify`] could not
    /// do (empty: everything started).
    NotifyTried {
        what: String,
        problems: Vec<String>,
    },
    /// The result of an [`Effect::Copy`]: how the text got to the
    /// clipboard, or why not.
    Copied {
        text: String,
        result: Result<Via, String>,
    },
}

impl Msg {
    /// A status pass of machine `host`.
    pub fn status(host: HostId, u: StatusUpdate) -> Msg {
        match host {
            HostId::Local => Msg::Status(Box::new(u)),
            host => Msg::Host(host, HostMsg::Status(Box::new(u))),
        }
    }

    /// A capture of a pane of machine `host`.
    pub fn preview(host: HostId, p: PreviewUpdate) -> Msg {
        match host {
            HostId::Local => Msg::Preview(Box::new(p)),
            host => Msg::Host(host, HostMsg::Preview(Box::new(p))),
        }
    }

    /// What a machine's worker reported (a machine of `[hosts]`).
    pub fn host_event(ev: HostEvent) -> Msg {
        Msg::Host(HostId::remote(ev.host), HostMsg::Event(Box::new(ev.kind)))
    }

    /// The end of an attach to `session`.
    pub fn attach_done(session: SessionKey, result: Result<(), String>) -> Msg {
        match session.host {
            HostId::Local => Msg::AttachDone {
                id: session.id,
                result,
            },
            host => Msg::Host(
                host,
                HostMsg::AttachDone {
                    id: session.id,
                    result,
                },
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    Quit,
    /// Start over with the config file as it is now, without leaving the
    /// screen: the workers stop and start again, and the list comes back
    /// as [`App::carry`] left it.
    Reload,
    /// Call machine `host` `to` (another machine: its `[hosts.<name>]`
    /// entry and what is kept under the name; this one: `[tui]
    /// machine_name`), then start over as for [`Effect::Reload`].
    RenameMachine {
        host: HostId,
        to: String,
    },
    /// Leave the TUI, attach to the session (of its machine), come back.
    Attach(SessionKey),
    Run(ActionRequest),
    Capture(CaptureRequest),
    /// Run a status pass now.
    RefreshStatus,
    /// Write these entries of the `[keys]` table to the config file (the
    /// runtime answers with [`Msg::KeysSaved`]).
    SaveKeys(Vec<KeyEdit>),
    /// Write these entries of the `[notify]` table to the config file (the
    /// runtime answers with [`Msg::NotifySaved`]).
    SaveNotify(Vec<TableEdit>),
    /// Play this sound (a name or a file) with the current `[notify]`
    /// player, stopping the one playing; answered with
    /// [`Msg::NotifyTried`].
    PlaySound(String),
    /// Stop the sound playing (a [`Effect::PlaySound`]'s, a test's) now.
    StopSound,
    /// Show a test notification for this event the way the current
    /// `[notify]` says; answered with [`Msg::NotifyTried`].
    TestNotify(NotifyEvent),
    /// Copy this text to the clipboard; answered with [`Msg::Copied`].
    Copy(String),
    /// Something for the other machines (only while `[hosts]` has some).
    Host(HostEffect),
}

/// What the runtime does for the other machines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostEffect {
    /// Tell machine `host`'s worker.
    Send { host: String, cmd: HostCmd },
    /// Save the groups shown of `host` to `[hosts.<host>] groups`, off the
    /// UI thread; answered with [`Msg::HostGroupsSaved`].
    SaveGroups {
        req: u64,
        host: String,
        groups: GroupSelection,
    },
    /// Store this view state (a machine's fold and its groups' folds, see
    /// [`view_key`]) in this machine's `meta` table, off the UI thread.
    SaveView { key: String, value: String },
}

// ----- modes and dialogs ---------------------------------------------------

/// What Enter does on a session row ([`App::enter_action`]): the one
/// answer `enter`, [`App::offers`] and the footer's label all use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnterAction {
    /// Its pane is live: attach, whatever the status word says.
    Attach,
    /// No live pane, and it can be started: ask, then start and attach.
    StartAttach,
    /// Neither: attach needs a live pane, and the start would be refused
    /// (by the busy guard or the core). Why, for the status line.
    Refused(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfirmKind {
    Delete(SessionKey),
    /// A group of a machine.
    DeleteGroup(HostId, String),
    StartAttach(SessionKey),
    /// Restart the sessions of these machines (recover): each machine with
    /// the count the dialog showed for it.
    Recover(Vec<(HostId, usize)>),
    /// Disconnect this machine while an action on it is still running.
    Disconnect(HostId),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Confirm {
    pub kind: ConfirmKind,
    pub title: String,
    pub message: String,
    /// Whether Enter means yes.
    pub default_yes: bool,
}

/// A one-line prompt about one session (rename, move) or one group
/// (rename: `id` and `session_title` are the group's name; for the
/// ungrouped sessions `id` is empty, which no group name can be).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prompt {
    /// The machine of the session or group.
    pub host: HostId,
    pub id: String,
    pub session_title: String,
    pub input: TextInput,
    pub error: Option<String>,
    /// Request in flight; the dialog closes when it succeeds.
    pub busy: Option<u64>,
    /// Tab completion state (move): the typed prefix and the index into
    /// the matching group names.
    pub completion: Option<(String, usize)>,
}

/// A field of the new-session dialog. `Title` is the session's name (the
/// dialog labels it "Name"); it comes first and has the focus when the
/// dialog opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NewField {
    /// The machine the session is created on: only while there are other
    /// machines ([`NewForm::machine`]); shown first, not in [`NewField::ALL`].
    Machine,
    Title,
    Path,
    Group,
    Tool,
    Account,
    Start,
}

impl NewField {
    /// In display order (the order Tab moves through), without the machine
    /// field ([`NewForm::fields`] has it when it is shown).
    pub const ALL: [NewField; 6] = [
        NewField::Title,
        NewField::Path,
        NewField::Group,
        NewField::Tool,
        NewField::Account,
        NewField::Start,
    ];
}

impl NewForm {
    /// Its fields in display (and Tab) order: the machine field first while
    /// it is shown.
    pub fn fields(&self) -> Vec<NewField> {
        let machine = (self.machine != MachineField::None).then_some(NewField::Machine);
        machine.into_iter().chain(NewField::ALL).collect()
    }

    /// The field `by` places after (before, when negative) the focused
    /// one, around at the ends.
    fn step_focus(&self, by: isize) -> NewField {
        let fields = self.fields();
        let n = fields.len();
        let pos = fields.iter().position(|f| *f == self.focus).unwrap_or(0);
        let step = by.rem_euclid(isize::try_from(n).unwrap_or(1));
        fields[(pos + step.unsigned_abs()) % n]
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewForm {
    /// The machine the session is created on (that of the selected row;
    /// for a child, the parent's).
    pub host: HostId,
    pub path: TextInput,
    pub title: TextInput,
    pub group: TextInput,
    /// Index into `Settings::tools`.
    pub tool: usize,
    /// 0 = config default, else `Settings::accounts[account - 1]`.
    pub account: usize,
    pub start: bool,
    pub focus: NewField,
    pub error: Option<String>,
    pub busy: Option<u64>,
    /// Create the session as a child of this one: (id, title).
    pub parent: Option<(String, String)>,
    /// The machine field: none without other machines (the dialog as it
    /// always was), a choice, or fixed (a child: its parent's machine).
    pub machine: MachineField,
    /// The path and group proposed for `host` (when the dialog opened, or
    /// the machine changed): a field still showing its proposal follows
    /// the next machine chosen.
    pub proposed: Box<(String, String)>,
}

/// A field of the fork dialog (`F`), in display (and Tab) order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForkField {
    Title,
    Group,
    Start,
}

impl ForkField {
    pub const ALL: [ForkField; 3] = [ForkField::Title, ForkField::Group, ForkField::Start];

    fn step(self, by: usize) -> ForkField {
        let n = ForkField::ALL.len();
        let pos = ForkField::ALL.iter().position(|f| *f == self).unwrap_or(0);
        ForkField::ALL[(pos + by) % n]
    }
}

/// The fork dialog: like the new-session dialog, with the name and group
/// prefilled (the source's path, tool and account are the fork's).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForkForm {
    /// The machine of the session forked (the fork is made there).
    pub host: HostId,
    /// The session forked: (id, title).
    pub source: (String, String),
    /// Prefilled with the default name; left as it is (or emptied), the
    /// core picks it (de-duplicated within the group: `-fork-2`, ...).
    pub title: TextInput,
    /// Prefilled with the source's group; empty: ungrouped.
    pub group: TextInput,
    pub start: bool,
    pub focus: ForkField,
    pub error: Option<String>,
    pub busy: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Dialog {
    Confirm(Confirm),
    New(NewForm),
    Fork(ForkForm),
    Rename(Prompt),
    Move(Prompt),
    RenameGroup(Prompt),
    /// Rename a machine (`id` and `session_title` are its name now).
    RenameMachine(Prompt),
    /// The groups of another machine shown here.
    Groups(GroupPicker),
}

impl Dialog {
    fn busy(&self) -> Option<u64> {
        match self {
            Dialog::Confirm(_) => None,
            Dialog::Groups(p) => p.busy,
            Dialog::New(f) => f.busy,
            Dialog::Fork(f) => f.busy,
            Dialog::Rename(p)
            | Dialog::Move(p)
            | Dialog::RenameGroup(p)
            | Dialog::RenameMachine(p) => p.busy,
        }
    }

    fn fail(&mut self, e: String) {
        match self {
            Dialog::Confirm(_) => {}
            Dialog::Groups(p) => {
                p.busy = None;
                p.error = Some(e);
            }
            Dialog::New(f) => {
                f.busy = None;
                f.error = Some(e);
            }
            Dialog::Fork(f) => {
                f.busy = None;
                f.error = Some(e);
            }
            Dialog::Rename(p)
            | Dialog::Move(p)
            | Dialog::RenameGroup(p)
            | Dialog::RenameMachine(p) => {
                p.busy = None;
                p.error = Some(e);
            }
        }
    }
}

/// The keybinding screen (the `keys` action, `?`): every action with its
/// keys, rebinding, unbinding, resetting.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeysView {
    /// Index into [`keys::ACTIONS`].
    pub selected: usize,
    pub state: KeysState,
    /// What the last key did (bound, refused, saved, ...).
    pub notice: Option<(String, Level)>,
}

impl KeysView {
    /// The selected action.
    pub fn cmd(&self) -> Cmd {
        keys::ACTIONS
            .get(self.selected)
            .map_or(Cmd::Down, |d| d.cmd)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum KeysState {
    #[default]
    Browse,
    /// The next key is bound to the selected action: instead of its keys,
    /// or (`add`) in addition to them. Esc cancels.
    Capture { add: bool },
    /// The captured `key` is `owner`'s: take it from there?
    Conflict { key: Key, add: bool, owner: Cmd },
    /// Reset every action to its default keys?
    ResetAll,
}

/// One setting on the notification screen (the `notify` action, `N`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotifyRow {
    Sound,
    InputSound,
    Volume,
    Desktop,
    Timeout,
    OnDone,
    OnInput,
    OnError,
    WhenAttached,
}

impl NotifyRow {
    /// Every row, in screen order.
    pub const ALL: [NotifyRow; 9] = [
        NotifyRow::Sound,
        NotifyRow::InputSound,
        NotifyRow::Volume,
        NotifyRow::Desktop,
        NotifyRow::Timeout,
        NotifyRow::OnDone,
        NotifyRow::OnInput,
        NotifyRow::OnError,
        NotifyRow::WhenAttached,
    ];

    pub fn label(self) -> &'static str {
        match self {
            NotifyRow::Sound => "Sound when done",
            NotifyRow::InputSound => "Sound for input / errors",
            NotifyRow::Volume => "Volume",
            NotifyRow::Desktop => "Desktop popup",
            NotifyRow::Timeout => "Popup closes after",
            NotifyRow::OnDone => "A turn finished",
            NotifyRow::OnInput => "Input needed",
            NotifyRow::OnError => "An error",
            NotifyRow::WhenAttached => "Attached session too",
        }
    }

    /// What the row means (the screen's status line).
    pub fn help(self) -> &'static str {
        match self {
            NotifyRow::Sound => {
                "Played when a session finishes its turn. ←/→ picks one and plays it."
            }
            NotifyRow::InputSound => {
                "Played when a session needs input (a permission prompt, a question) or fails."
            }
            NotifyRow::Volume => "How loud the sounds play, as on a volume slider. ←/→ plays it.",
            NotifyRow::Desktop => {
                "A notification (notify-send) naming the session and what it did or asks."
            }
            NotifyRow::Timeout => "How long the popup stays before it closes by itself.",
            NotifyRow::OnDone => "Notify when a session finishes its turn.",
            NotifyRow::OnInput => "Notify on a permission prompt, a question or a NEED: line.",
            NotifyRow::OnError => "Notify when a session fails (an API error).",
            NotifyRow::WhenAttached => {
                "Notify for a session a terminal is attached to as well (you are looking at it)."
            }
        }
    }

    /// The screen's section of the row.
    pub fn section(self) -> &'static str {
        match self {
            NotifyRow::Sound | NotifyRow::InputSound | NotifyRow::Volume => "SOUND",
            NotifyRow::Desktop | NotifyRow::Timeout => "POPUP",
            _ => "NOTIFY FOR",
        }
    }

    /// The `[notify]` entry the row edits.
    fn key(self) -> &'static str {
        match self {
            NotifyRow::Sound => "sound",
            NotifyRow::InputSound => "input_sound",
            NotifyRow::Volume => "volume",
            NotifyRow::Desktop => "desktop",
            NotifyRow::Timeout => "timeout_ms",
            NotifyRow::OnDone | NotifyRow::OnInput | NotifyRow::OnError => "events",
            NotifyRow::WhenAttached => "when_attached",
        }
    }

    /// The event a test from this row shows.
    pub fn event(self) -> NotifyEvent {
        match self {
            NotifyRow::InputSound | NotifyRow::OnInput => NotifyEvent::Input,
            NotifyRow::OnError => NotifyEvent::Error,
            _ => NotifyEvent::Done,
        }
    }

    fn toggled_event(self) -> Option<NotifyEvent> {
        match self {
            NotifyRow::OnDone => Some(NotifyEvent::Done),
            NotifyRow::OnInput => Some(NotifyEvent::Input),
            NotifyRow::OnError => Some(NotifyEvent::Error),
            _ => None,
        }
    }
}

/// Volumes the notification screen offers (percent).
pub const NOTIFY_VOLUMES: [u32; 10] = [10, 20, 30, 40, 50, 60, 70, 80, 90, 100];

/// Popup durations the notification screen offers (ms).
pub const NOTIFY_TIMEOUTS: [u64; 12] = [
    1_000, 2_000, 3_000, 4_000, 5_000, 6_000, 8_000, 10_000, 15_000, 20_000, 30_000, 60_000,
];

/// The notification screen.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NotifyView {
    /// Index into [`NotifyRow::ALL`].
    pub selected: usize,
    /// What the last key did.
    pub notice: Option<(String, Level)>,
}

impl NotifyView {
    pub fn row(&self) -> NotifyRow {
        NotifyRow::ALL
            .get(self.selected)
            .copied()
            .unwrap_or(NotifyRow::Sound)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    Normal,
    /// Editing the incremental filter.
    Filter(TextInput),
    /// The keybinding screen.
    Keys(KeysView),
    /// The notification screen.
    Notify(NotifyView),
    Dialog(Dialog),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Info,
    Ok,
    Error,
}

/// A transient status-line message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Flash {
    pub text: String,
    pub level: Level,
    pub until: Instant,
}

#[derive(Debug, Clone)]
struct InFlight {
    /// The machine the action runs on.
    host: HostId,
    label: String,
    session: Option<SessionKey>,
    quiet: bool,
    /// The group a `DeleteGroup` removes: its collapsed state is dropped
    /// once the delete succeeded (never before: a failed delete leaves the
    /// group as it was).
    deleted_group: Option<String>,
    /// The (old, new) names of a `RenameGroup`: its collapsed state, the
    /// `-g` scope and the selection move to the new name once it succeeded.
    renamed_group: Option<(Option<String>, String)>,
    /// How the groups shown of another machine follow once the action
    /// succeeded (a new session in a group not shown, a renamed group, ...).
    follow: Option<remote::Follow>,
    /// A recover of this machine while there are others: its result names
    /// it.
    recover_here: bool,
    /// A recover (of any machine): `v` leaves its machine out meanwhile.
    recover: bool,
}

// ----- preview -------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct PreviewEntry {
    pub lines: Vec<Line<'static>>,
    pub error: Option<PreviewError>,
    pub activity: i64,
    pub captured_at_ms: i64,
    pub requested: usize,
    /// Lines recorded when the session ended (not a live capture).
    pub recorded: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Preview {
    /// Session the preview shows (the selected one), of machine `host`.
    pub target: Option<String>,
    /// The machine of `target`.
    pub host: HostId,
    /// When to capture (or check whether to capture) next.
    pub due: Option<Instant>,
    /// The captures in flight, at most one per machine (a slow machine
    /// holds up only its own previews).
    pub in_flight: HashMap<HostId, (SessionKey, Instant)>,
    pub cache: HashMap<SessionKey, PreviewEntry>,
    /// When another machine's session was last asked for its output (at
    /// most once per [`REMOTE_PREVIEW_GAP`] each).
    pub remote_asked: HashMap<SessionKey, Instant>,
}

impl Preview {
    /// The session the preview shows.
    pub fn target_key(&self) -> Option<SessionKey> {
        self.target
            .as_ref()
            .map(|id| SessionKey::new(self.host.clone(), id.clone()))
    }

    fn set_target(&mut self, key: Option<SessionKey>) {
        match key {
            Some(k) => {
                self.host = k.host;
                self.target = Some(k.id);
            }
            None => {
                self.host = HostId::Local;
                self.target = None;
            }
        }
    }
}

// ----- the app -------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fallback {
    /// Keep the same index (clamped): the next row takes the place of a
    /// removed one.
    Clamp,
    /// Jump to the first session row (filter edits).
    FirstSession,
}

#[derive(Debug)]
pub struct App {
    pub settings: Settings,
    /// This machine's world: its sessions, groups, last status pass and
    /// fold state. Always there.
    pub local: World,
    /// The other machines made known with [`App::add_host`], by name. While
    /// there is one, the list has a row per machine.
    pub remotes: Vec<World>,
    /// Archived sessions are listed too (toggle `A`).
    pub show_archived: bool,
    /// The signal that ended the TUI, if one did.
    pub exit_signal: Option<i32>,
    pub filter: String,
    pub status_filter: Option<Status>,
    pub rows: Vec<Row>,
    pub selected: usize,
    pub scroll: usize,
    pub mode: Mode,
    pub flash: Option<Flash>,
    actions: HashMap<u64, InFlight>,
    select_on_appear: Option<SessionKey>,
    pub preview: Preview,
    pub size: (u16, u16),
    /// Something visible changed; the runtime redraws and clears it.
    pub dirty: bool,
    next_req: u64,
    pub now: Now,
    /// A worker died; shown permanently.
    pub fatal: Option<String>,
    /// Wall-clock ms when the next relative-age label changes.
    age_due: Option<i64>,
    /// What every key does (defaults, `[keys]`, the keybinding screen).
    pub keymap: Keymap,
    /// Actions changed on the keybinding screen and not saved yet.
    keys_dirty: Vec<Cmd>,
    /// `[notify]` as the notification screen left it.
    pub notify: NotifyConfig,
    /// `[notify]` entries changed on the notification screen and not saved
    /// yet.
    notify_dirty: Vec<&'static str>,
    /// Saves of another machine's groups made because an action moved a
    /// session out of them ([`remote::Follow`]): request → (machine, the
    /// group now shown, if one depends on it). The last selection asked
    /// for per machine (by a follow, the picker or a quit) is in
    /// `groups_wanted` until its save answered: every save builds on it.
    follow_saves: HashMap<u64, (HostId, Option<String>)>,
    groups_wanted: HashMap<HostId, (u64, GroupSelection)>,
    /// [`Msg::ConfigChanged`] arrived and [`Effect::Reload`] was not asked
    /// for yet (a dialog is open, or an action is in flight).
    reload_wanted: bool,
    /// The machine whose row is selected once it is listed ([`Carry`]).
    select_host_on_appear: Option<HostId>,
}

/// What of the list outlives an [`Effect::Reload`]: the selected session
/// and the filters.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Carry {
    pub selected: Option<SessionKey>,
    pub filter: String,
    pub status_filter: Option<Status>,
    pub show_archived: bool,
    /// The machine whose row was selected (after a rename: under its new
    /// name).
    pub host_row: Option<HostId>,
    /// A machine to connect once the TUI is back (renamed while
    /// connected: its connection was closed for it).
    pub connect: Option<String>,
    /// Shown in the status line once the TUI is back.
    pub note: Option<(String, Level)>,
}

/// Apply one status pass to the world of its machine. `scope` (`-g`) keeps
/// only that group's sessions and group; `local`: a group's stored
/// collapsed flag is taken the first time the group is seen (another
/// machine's fold state is this machine's view, not its flag). Returns
/// whether anything shown changed (nothing is applied otherwise, except
/// the pass time).
fn apply_status(
    w: &mut World,
    u: StatusUpdate,
    scope: Option<&str>,
    show_archived: bool,
    local: bool,
) -> bool {
    let first = !w.loaded;
    w.loaded = true;
    // The pass time alone does not force a redraw: it is shown with the
    // next frame drawn for any other reason.
    w.pass_ms = Some(u.elapsed.as_secs_f64() * 1000.0);
    let snapshot_changed = u.snapshot.as_ref().is_some_and(|n| {
        w.snapshot
            .as_ref()
            .is_none_or(|o| o.server_running != n.server_running || o.sessions != n.sessions)
    });
    let sessions: Option<Vec<Session>> = u.sessions.map(|v| {
        v.into_iter()
            .filter(|s| scope.is_none_or(|g| s.group.as_deref() == Some(g)))
            .collect()
    });
    let groups: Option<Vec<Group>> = u.groups.map(|g| {
        g.into_iter()
            .filter(|g| scope.is_none_or(|s| s == g.name))
            .collect()
    });
    let changed = first
        || u.error != w.pass_error
        || u.tmux_error != w.tmux_error
        || snapshot_changed
        || groups.as_ref().is_some_and(|g| *g != w.groups)
        || sessions.as_ref().is_some_and(|new| *new != w.all_sessions)
        || u.deaths.as_ref().is_some_and(|d| *d != w.deaths)
        || u.recover.is_some_and(|r| r != w.recover);
    if !changed {
        return false;
    }
    w.pass_error = u.error;
    w.tmux_error = u.tmux_error;
    if let Some(d) = u.deaths {
        w.deaths = d;
    }
    if let Some(r) = u.recover {
        w.recover = r;
    }
    if let Some(groups) = groups {
        for g in &groups {
            if w.known_groups.insert(g.name.clone()) && local && g.collapsed {
                w.collapsed.insert(Some(g.name.clone()));
            }
        }
        w.groups = groups;
    }
    if let Some(sessions) = sessions {
        w.all_sessions = sessions;
        w.refilter(show_archived);
    }
    if u.snapshot.is_some() {
        w.snapshot = u.snapshot;
    }
    true
}

impl App {
    pub fn new(settings: Settings, size: (u16, u16), now: Now) -> App {
        let settings_notify = settings.notify.clone();
        App {
            settings,
            local: World::new(HostId::Local),
            remotes: Vec::new(),
            show_archived: false,
            exit_signal: None,
            filter: String::new(),
            status_filter: None,
            rows: Vec::new(),
            selected: 0,
            scroll: 0,
            mode: Mode::Normal,
            flash: None,
            actions: HashMap::new(),
            select_on_appear: None,
            preview: Preview::default(),
            size,
            dirty: true,
            next_req: 1,
            now,
            fatal: None,
            age_due: None,
            keymap: Keymap::default(),
            keys_dirty: Vec::new(),
            notify: settings_notify,
            notify_dirty: Vec::new(),
            follow_saves: HashMap::new(),
            groups_wanted: HashMap::new(),
            reload_wanted: false,
            select_host_on_appear: None,
        }
    }

    /// Use these key bindings (from `[keys]`); problems with them are
    /// announced in the status line, marked in the header while they last
    /// and listed on the keybinding screen.
    pub fn set_keymap(&mut self, keymap: Keymap) {
        self.keymap = keymap;
        let problems = self.keymap.problems();
        if let Some(first) = problems.first() {
            let mut text = format!("config [keys]: {first}");
            let more = problems.len() - 1;
            if more > 0 {
                text.push_str(&format!(" (+{more} more"));
                if let Some(k) = self.keymap.label(Cmd::Keys) {
                    text.push_str(&format!("; {k} lists them"));
                }
                text.push(')');
            }
            self.flash(text, Level::Error);
        }
        self.dirty = true;
    }

    // ----- machines ----------------------------------------------------------

    /// Make another machine known by its `[hosts.<name>]` name: it gets a
    /// world of its own (empty, not loaded), listed after this machine,
    /// among the others by name, and from now on the list has a row per
    /// machine. Its status passes arrive as [`Msg::Host`] with its
    /// [`HostId`] ([`Msg::status`]). Returns false, and changes nothing, for a name already
    /// known, an empty one or `local` in any case (this machine's).
    pub fn add_host(&mut self, name: &str) -> bool {
        if name.is_empty()
            || name.eq_ignore_ascii_case(HostId::LOCAL_LABEL)
            || name.eq_ignore_ascii_case(&self.settings.machine_name)
        {
            return false;
        }
        let host = HostId::remote(name);
        let at = match self.remotes.binary_search_by(|w| w.host.cmp(&host)) {
            Ok(_) => return false,
            Err(at) => at,
        };
        let key = self.selected_key();
        self.remotes.insert(at, World::new(host));
        self.rebuild(key, Fallback::Clamp);
        true
    }

    /// Forget another machine: its world and fold state, the busy markers
    /// of its sessions, its preview captures. Returns false when it is not
    /// known (this machine cannot be removed).
    pub fn remove_host(&mut self, host: &HostId) -> bool {
        let Some(i) = self.remotes.iter().position(|w| w.host == *host) else {
            return false;
        };
        let key = self.selected_key();
        self.remotes.remove(i);
        self.preview.cache.retain(|k, _| k.host != *host);
        self.preview.remote_asked.retain(|k, _| k.host != *host);
        self.preview.in_flight.remove(host);
        if self
            .select_on_appear
            .as_ref()
            .is_some_and(|k| k.host == *host)
        {
            self.select_on_appear = None;
        }
        self.rebuild(key, Fallback::Clamp);
        true
    }

    /// Every machine's world: this machine's first, then the others by
    /// name.
    pub fn worlds(&self) -> impl Iterator<Item = &World> {
        std::iter::once(&self.local).chain(self.remotes.iter())
    }

    pub fn world(&self, host: &HostId) -> Option<&World> {
        match host {
            HostId::Local => Some(&self.local),
            HostId::Remote(_) => self.remotes.iter().find(|w| w.host == *host),
        }
    }

    fn world_mut(&mut self, host: &HostId) -> Option<&mut World> {
        match host {
            HostId::Local => Some(&mut self.local),
            HostId::Remote(_) => self.remotes.iter_mut().find(|w| w.host == *host),
        }
    }

    /// The list has a row per machine (another machine than this one is
    /// known).
    pub fn hosts_shown(&self) -> bool {
        !self.remotes.is_empty()
    }

    /// The sessions the list can show, of every machine.
    pub fn listed_sessions(&self) -> impl Iterator<Item = &Session> {
        self.worlds().flat_map(|w| w.sessions.iter())
    }

    /// Some machine of `[hosts]` is watched (its rows have a link).
    pub fn has_machines(&self) -> bool {
        self.worlds().any(|w| w.link.is_some())
    }

    /// Whether the keybinding screen lists `cmd`: the actions for other
    /// machines only while there are some (without `[hosts]` the screen
    /// stays as it was).
    pub fn action_listed(&self, cmd: Cmd) -> bool {
        !matches!(cmd, Cmd::Connect | Cmd::HostGroups) || self.has_machines()
    }

    /// The sessions the header counts: this machine's and those of the
    /// connected machines ([`World::live`]); rows shown from a cache are
    /// not counted.
    pub fn counted_sessions(&self) -> impl Iterator<Item = &Session> {
        self.worlds()
            .filter(|w| w.live())
            .flat_map(|w| w.sessions.iter())
    }

    /// This machine's clock in ms, as machine `host` has it: with that
    /// machine's clock offset when it is applied (ages of its sessions are
    /// shown against its own clock).
    pub fn now_for(&self, host: &HostId) -> i64 {
        let s = self
            .world(host)
            .and_then(|w| w.link.as_ref())
            .map_or(0, Link::clock_s);
        self.now.wall_ms.saturating_add(s.saturating_mul(1000))
    }

    // ----- queries ---------------------------------------------------------

    pub fn areas(&self) -> layout::Areas {
        layout::compute(Rect::new(0, 0, self.size.0, self.size.1))
    }

    fn list_height(&self) -> usize {
        usize::from(self.areas().list_inner.height)
    }

    /// Lines the preview body can show, if a preview is visible.
    pub fn preview_lines(&self) -> Option<usize> {
        self.areas()
            .preview
            .map(|p| usize::from(p.body.height))
            .filter(|h| *h > 0)
    }

    pub fn session(&self, key: &SessionKey) -> Option<&Session> {
        self.world(&key.host)?.session(&key.id)
    }

    /// How the session's current (last) launch ended, if it did.
    pub fn last_death(&self, host: &HostId, s: &Session) -> Option<&DeathRecord> {
        self.world(host)?.last_death(s)
    }

    /// Non-archived sessions of every machine (what counts and summaries
    /// show).
    pub fn active_sessions(&self) -> impl Iterator<Item = &Session> {
        self.listed_sessions().filter(|s| s.archived_at.is_none())
    }

    /// Rebuild every machine's `sessions` for the archived toggle.
    fn refilter(&mut self) {
        let show = self.show_archived;
        self.local.refilter(show);
        for w in &mut self.remotes {
            w.refilter(show);
        }
    }

    pub fn selected_row(&self) -> Option<&Row> {
        self.rows.get(self.selected)
    }

    /// The session a row shows (`None` for headers).
    pub fn row_session(&self, row: &Row) -> Option<&Session> {
        match row {
            Row::Session { host, index, .. } => self.world(host)?.sessions.get(*index),
            Row::Host { .. } | Row::Group { .. } => None,
        }
    }

    /// Whether the row's machine is live ([`World::live`]).
    fn row_live(&self, row: &Row) -> bool {
        self.world(row.host()).is_some_and(World::live)
    }

    pub fn selected_session(&self) -> Option<&Session> {
        self.row_session(self.rows.get(self.selected)?)
    }

    /// The machine of the selected row.
    pub fn selected_host(&self) -> Option<&HostId> {
        self.selected_row().map(Row::host)
    }

    /// The selected session, by machine and id.
    pub fn selected_session_key(&self) -> Option<SessionKey> {
        let row = self.selected_row()?;
        let s = self.row_session(row)?;
        Some(SessionKey::new(row.host().clone(), s.id.clone()))
    }

    fn row_key(&self, row: &Row) -> Option<RowKey> {
        match row {
            Row::Host { host, .. } => Some(RowKey::Host(host.clone())),
            Row::Group { host, name, .. } => Some(RowKey::Group(host.clone(), name.clone())),
            Row::Session { host, .. } => self
                .row_session(row)
                .map(|s| RowKey::Session(SessionKey::new(host.clone(), s.id.clone()))),
        }
    }

    fn row_is(&self, row: &Row, key: &RowKey) -> bool {
        match (row, key) {
            (Row::Host { host, .. }, RowKey::Host(h)) => host == h,
            (Row::Group { host, name, .. }, RowKey::Group(h, n)) => host == h && name == n,
            (Row::Session { host, .. }, RowKey::Session(k)) => {
                *host == k.host && self.row_session(row).is_some_and(|s| s.id == k.id)
            }
            _ => false,
        }
    }

    fn selected_key(&self) -> Option<RowKey> {
        self.row_key(self.rows.get(self.selected)?)
    }

    fn find(&self, key: &RowKey) -> Option<usize> {
        self.rows.iter().position(|r| self.row_is(r, key))
    }

    pub fn pane(&self, host: &HostId, s: &Session) -> Option<&PaneInfo> {
        self.world(host)?.pane(s)
    }

    /// Whether the session's tmux session has a live pane (as of the last
    /// status pass of its machine): the core's own predicate
    /// ([`crate::core::TmuxSnapshot::pane_live`]), not the status word.
    /// Attach needs one, start refuses one; `session show` says "running"
    /// by the same fact.
    pub fn pane_live(&self, host: &HostId, s: &Session) -> bool {
        self.world(host).is_some_and(|w| w.pane_live(s))
    }

    /// Something runs, or is meant to run: a live pane, or a live status
    /// (a launch whose end the core has not recorded, e.g. one still
    /// creating its tmux session). What stop and restart act on, what
    /// start refuses and what `recover` leaves alone.
    pub fn running(&self, host: &HostId, s: &Session) -> bool {
        s.status.is_live() || self.pane_live(host, s)
    }

    /// Starting `s` is taken by the reducer (no action in flight on it)
    /// and not refused by the core (nothing running, not archived).
    fn startable(&self, host: &HostId, s: &Session) -> bool {
        !self.running(host, s) && s.archived_at.is_none() && self.pending_of(host, &s.id).is_none()
    }

    /// What is being done to session `id` of machine `host` ("stopping",
    /// ...), while an action on it is in flight.
    pub fn pending_of(&self, host: &HostId, id: &str) -> Option<&String> {
        self.world(host)?.pending.get(id)
    }

    /// Why an action on session `key` is not taken now: one is in flight.
    fn busy_message(&self, key: &SessionKey) -> Option<String> {
        let p = self.pending_of(&key.host, &key.id)?;
        Some(format!("{} is busy ({p}…)", self.title_of(key)))
    }

    /// What Enter does on session `s` of machine `host`.
    pub fn enter_action(&self, host: &HostId, s: &Session) -> EnterAction {
        let world = self.world(host);
        if let Some(w) = world.filter(|w| !w.live()) {
            return EnterAction::Refused(self.not_connected_message(&w.host));
        }
        if self.pane_live(host, s) {
            return EnterAction::Attach;
        }
        let key = SessionKey::new(host.clone(), s.id.clone());
        if self.startable(host, s) {
            return EnterAction::StartAttach;
        }
        EnterAction::Refused(if let Some(busy) = self.busy_message(&key) {
            busy
        } else if s.archived_at.is_some() && !host.is_local() {
            // (archiving is not an action of the TUI: it is done there)
            format!(
                "{} on {host} is archived: unarchive it there to start it ({})",
                s.title,
                unarchive_command(host, &s.id)
            )
        } else if s.archived_at.is_some() {
            format!(
                "{} is archived: unarchive it to start it ({})",
                s.title,
                unarchive_command(host, &s.id)
            )
        } else {
            // A live status without a pane: its launch is still open (its
            // tmux session not created yet, or not visible to this pass).
            format!(
                "{} is {} but has no live pane yet: nothing to attach to",
                s.title, s.status
            )
        })
    }

    /// Last activity of a session: the most recent of pane activity, stored
    /// activity and status change.
    pub fn activity_ms(&self, host: &HostId, s: &Session) -> i64 {
        match self.world(host) {
            Some(w) => w.activity_ms(s),
            None => s.last_activity_at.unwrap_or(0).max(s.status_updated_at),
        }
    }

    /// When the next shown age label ("5s", "3m", ...) changes its text.
    fn next_age_change(&self) -> Option<i64> {
        let now = self.now.wall_ms;
        // Saturating: stored times come from other programs too (an
        // imported "last activity" far in the future must not overflow).
        // `shift`: what that machine's clock is ahead of this one (ms); the
        // answer is of this machine's clock.
        let next = |t: i64, shift: i64| -> i64 {
            let now = now.saturating_add(shift);
            let age = now.saturating_sub(t).max(0);
            let unit = if age < 60_000 {
                1_000
            } else if age < 3_600_000 {
                60_000
            } else if age < 86_400_000 {
                3_600_000
            } else {
                86_400_000
            };
            t.saturating_add((age / unit + 1).saturating_mul(unit))
                .saturating_sub(shift)
        };
        let shift_of = |h: &HostId| self.now_for(h).saturating_sub(now);
        let selected = self
            .selected_row()
            .map(Row::host)
            .zip(self.selected_session())
            .map(|(h, s)| next(s.status_updated_at, shift_of(h)));
        // "as of 4m ago" of a machine shown from what was known before
        let stale = self
            .worlds()
            .filter(|w| w.dimmed())
            .filter_map(|w| w.link.as_ref()?.data_ms)
            .map(|t| next(t, 0));
        self.worlds()
            .flat_map(|w| {
                let shift = shift_of(&w.host);
                w.sessions
                    .iter()
                    .map(move |s| next(w.activity_ms(s), shift))
            })
            .chain(selected)
            .chain(stale)
            .min()
    }

    pub fn filtering(&self) -> bool {
        !self.filter.trim().is_empty() || self.status_filter.is_some()
    }

    /// The fold the collapse key takes on a session row: its group (one
    /// with a header), else its machine's row.
    fn fold_of_session(&self, host: &HostId, s: &Session) -> Option<RowKey> {
        let group = RowKey::Group(host.clone(), s.group.clone());
        if self.find(&group).is_some() {
            return Some(group);
        }
        let machine = RowKey::Host(host.clone());
        self.find(&machine).map(|_| machine)
    }

    /// A waiting session the list does not show because its group is
    /// collapsed or its machine folded (and that matches the text filter):
    /// what `next_waiting` unfolds.
    fn hidden_waiting(&self) -> Option<(SessionKey, Option<String>)> {
        let hosts = self.hosts_shown();
        let name = |w: &World| -> Option<String> { hosts.then(|| self.label(&w.host).to_string()) };
        let names: Vec<Option<String>> = self.worlds().map(name).collect();
        let how = rows::filter_mode_on(
            self.worlds()
                .zip(&names)
                .flat_map(|(w, n)| w.sessions.iter().map(move |s| (n.as_deref(), s))),
            &self.filter,
        );
        self.worlds()
            .zip(&names)
            .filter(|(w, _)| w.live())
            .find_map(|(w, n)| {
                w.sessions
                    .iter()
                    .find(|s| {
                        s.status == Status::Waiting
                            && ((hosts && w.folded) || w.collapsed.contains(&s.group))
                            && rows::matches_on(s, n.as_deref(), &self.filter, how)
                    })
                    .map(|s| {
                        (
                            SessionKey::new(w.host.clone(), s.id.clone()),
                            s.group.clone(),
                        )
                    })
            })
    }

    /// Whether `cmd` does something for the selected row right now: the
    /// reducer takes it (no "select a session first", no busy session, no
    /// folding while filtering) and the core does not refuse what it asks
    /// for (starting a live or archived session, stopping a stopped one,
    /// acknowledging without a finished turn, deleting the ungrouped
    /// pseudo-group). The footer offers the selection's actions only when
    /// this holds. Actions that do not depend on the selection (moving,
    /// filters, the keybinding screen, quit) are always offered.
    pub fn offers(&self, cmd: Cmd) -> bool {
        let row = self.selected_row();
        let host = row.map(Row::host);
        let s = self.selected_session();
        let hs = host.zip(s);
        let busy = self
            .selected_session_key()
            .is_some_and(|k| self.pending_of(&k.host, &k.id).is_some());
        // Something to stop: a live status, or a live pane (start refuses
        // a live pane whatever the status says).
        let running = hs.is_some_and(|(h, s)| self.running(h, s));
        let archived = s.is_some_and(|s| s.archived_at.is_some());
        let startable = hs.is_some_and(|(h, s)| self.startable(h, s));
        let group = match row {
            Some(Row::Group {
                name, collapsed, ..
            }) => Some((name, *collapsed)),
            _ => None,
        };
        // A row that folds: a group's or a machine's.
        let fold = match row {
            Some(Row::Group { collapsed, .. } | Row::Host { collapsed, .. }) => Some(*collapsed),
            _ => None,
        };
        let folds = !self.filtering();
        // Another machine's rows offer its actions only while they are live
        // ([`World::live`]); otherwise connect, its groups, folding (and
        // what does not depend on the selection).
        let link = host
            .and_then(|h| self.world(h))
            .and_then(|w| w.link.as_ref());
        let not_live = host.and_then(|h| self.world(h)).is_some_and(|w| !w.live());
        // (a machine's name here needs no connection)
        let names_machine = cmd == Cmd::Rename && matches!(row, Some(Row::Host { .. }));
        if not_live
            && !names_machine
            && matches!(
                cmd,
                Cmd::Start
                    | Cmd::Stop
                    | Cmd::Restart
                    | Cmd::Ack
                    | Cmd::Delete
                    | Cmd::NewChild
                    | Cmd::Move
                    | Cmd::Rename
                    | Cmd::Fork
                    | Cmd::ForkOptions
                    | Cmd::New
            )
        {
            return false;
        }
        match cmd {
            Cmd::Attach => match row {
                // (Enter connects a machine that is not connected)
                Some(Row::Host { .. }) => folds || link.is_some_and(Link::needs_connect),
                Some(Row::Group { .. }) => folds,
                // a live pane: attach; otherwise start first (asks)
                Some(Row::Session { .. }) => hs.is_some_and(|(h, s)| {
                    !matches!(self.enter_action(h, s), EnterAction::Refused(_))
                }),
                None => false,
            },
            Cmd::ToggleGroup => folds && fold.is_some(),
            Cmd::Expand => folds && fold.is_some_and(|c| c),
            Cmd::Collapse => {
                folds
                    && match (fold, hs) {
                        (Some(collapsed), _) => !collapsed,
                        // a session folds its group (one with a header) or
                        // its machine
                        (None, Some((h, s))) => self.fold_of_session(h, s).is_some(),
                        (None, None) => false,
                    }
            }
            Cmd::Start => startable,
            Cmd::Stop => running && !busy,
            Cmd::Restart => running && !archived && !busy,
            Cmd::Ack => {
                !busy
                    && s.is_some_and(|s| {
                        s.status == Status::Waiting
                            && s.status_detail.as_deref()
                                == Some(crate::core::hook::DETAIL_TURN_COMPLETE)
                    })
            }
            Cmd::Delete => match (row, group) {
                (_, Some((name, _))) => name.is_some(),
                (Some(Row::Host { .. }), _) => false,
                _ => s.is_some() && !busy,
            },
            Cmd::NewChild | Cmd::Move => s.is_some(),
            // (only reads the row: a machine that is not live is fine)
            Cmd::CopyName => s.is_some(),
            // (on the ungrouped header: put them all into a new group)
            // (a machine row: its name here, whatever its connection)
            Cmd::Rename => group.is_some() || s.is_some() || matches!(row, Some(Row::Host { .. })),
            // (forking only reads the source: running or busy is fine)
            Cmd::Fork | Cmd::ForkOptions => s.is_some_and(|s| s.fork_refusal().is_none()),
            Cmd::NextWaiting => {
                let listed = self.rows.iter().any(|r| {
                    self.row_live(r)
                        && self
                            .row_session(r)
                            .is_some_and(|s| s.status == Status::Waiting)
                });
                // (a hidden one is found by unfolding, which a filter does
                // not allow)
                listed || (!self.filtering() && self.hidden_waiting().is_some())
            }
            Cmd::Recover => self.recover_total() > 0,
            Cmd::ClearFilters => self.filtering(),
            Cmd::Connect => link.is_some_and(|l| l.worker_died.is_none()),
            Cmd::HostGroups => link.is_some_and(|l| {
                l.worker_died.is_none() && (l.last_contact_ms.is_some() || l.data_ms.is_some())
            }),
            Cmd::Down
            | Cmd::Up
            | Cmd::Top
            | Cmd::Bottom
            | Cmd::PageDown
            | Cmd::PageUp
            | Cmd::HalfPageDown
            | Cmd::HalfPageUp
            | Cmd::New
            | Cmd::ToggleArchived
            | Cmd::Filter
            | Cmd::NextStatus
            | Cmd::PrevStatus
            | Cmd::Keys
            | Cmd::Notify
            | Cmd::Quit
            | Cmd::FilterDown
            | Cmd::FilterUp
            | Cmd::FilterKeep
            | Cmd::FilterClear
            | Cmd::QuitAnywhere => true,
        }
    }

    /// The earliest timer the runtime must wake up for.
    pub fn next_deadline(&self) -> Option<Instant> {
        let mut d: Option<Instant> = None;
        let mut take = |t: Option<Instant>| {
            if let Some(t) = t {
                d = Some(d.map_or(t, |c| c.min(t)));
            }
        };
        take(self.flash.as_ref().map(|f| f.until));
        // While a capture is in flight its result wakes us; an expired `due`
        // must not turn the event loop into a busy loop meanwhile.
        take(self.preview.due.filter(|_| !self.target_in_flight()));
        take(self.age_due.map(|due| {
            let wait = u64::try_from(due - self.now.wall_ms).unwrap_or(0);
            self.now.mono + Duration::from_millis(wait)
        }));
        take(
            self.preview
                .in_flight
                .values()
                .map(|(_, since)| *since + PREVIEW_IN_FLIGHT_TIMEOUT)
                .min(),
        );
        d
    }

    // ----- the reducer -----------------------------------------------------

    pub fn update(&mut self, msg: Msg, now: Now) -> Vec<Effect> {
        self.now = now;
        let mut fx = Vec::new();
        match msg {
            Msg::Key(k) => self.on_key(k, &mut fx),
            Msg::Paste(s) => self.on_paste(&s),
            Msg::Resize(w, h) => {
                self.size = (w, h);
                self.ensure_visible();
                self.dirty = true;
                if self.preview.target.is_some() {
                    self.preview.due = Some(now.mono + PREVIEW_DEBOUNCE);
                }
            }
            Msg::Status(u) => self.on_status(HostId::Local, *u),
            Msg::Preview(p) => self.on_preview(HostId::Local, *p),
            Msg::ActionDone(o) => self.on_action_done(o, &mut fx),
            Msg::AttachDone { id, result } => {
                self.on_attach_done(SessionKey::local(id), result, &mut fx);
            }
            Msg::Host(host, m) => match m {
                HostMsg::Status(u) => self.on_status(host, *u),
                HostMsg::Preview(p) => self.on_preview(host, *p),
                HostMsg::AttachDone { id, result } => {
                    self.on_attach_done(SessionKey::new(host, id), result, &mut fx);
                }
                HostMsg::Event(ev) => self.on_host_event(host, *ev, &mut fx),
            },
            Msg::HostGroupsSaved {
                req,
                host,
                groups,
                result,
            } => self.on_host_groups_saved(req, &host, groups, result, &mut fx),
            Msg::WorkerDied(name) => {
                let text =
                    format!("internal error: the {name} worker stopped; restart agent-swarm");
                self.fatal = Some(text.clone());
                self.flash(text, Level::Error);
            }
            Msg::Tick => {}
            Msg::Signal(sig) => {
                self.exit_signal = Some(sig);
                self.quit(&mut fx);
            }
            Msg::ConfigChanged => self.reload_wanted = true,
            Msg::Progress(text) => {
                let text = if self.recovering_here() {
                    remote::name_recover_here(&text)
                } else {
                    text
                };
                self.flash(text, Level::Info);
            }
            Msg::KeysSaved { edits, result } => self.on_keys_saved(&edits, result),
            Msg::NotifySaved { edits, result } => self.on_notify_saved(&edits, result),
            Msg::NotifyTried { what, problems } => self.on_notify_tried(&what, problems),
            Msg::Copied { text, result } => match result {
                Ok(Via::Tool) => self.flash(format!("copied {text}"), Level::Info),
                Ok(Via::Terminal) => {
                    self.flash(format!("copied {text} (through the terminal)"), Level::Info);
                }
                Err(e) => self.flash(format!("copying {text} failed: {e}"), Level::Error),
            },
        }
        if self.reload_wanted && self.can_reload() && !fx.contains(&Effect::Quit) {
            self.reload_wanted = false;
            // (as at a quit: nothing answers after the workers stopped)
            self.quit_saves(&mut fx);
            fx.push(Effect::Reload);
        }
        if self.flash.as_ref().is_some_and(|f| f.until <= now.mono) {
            self.flash = None;
            self.dirty = true;
        }
        self.sync_preview(&mut fx);
        if self.age_due.is_some_and(|d| d <= now.wall_ms) {
            self.dirty = true;
        }
        if self.dirty {
            // A frame is about to be drawn: its age labels change next at...
            self.age_due = self.next_age_change();
        }
        fx
    }

    fn on_attach_done(
        &mut self,
        session: SessionKey,
        result: Result<(), String>,
        fx: &mut Vec<Effect>,
    ) {
        if let Err(e) = result {
            let title = self.title_of(&session);
            self.flash(format!("attach {title} failed: {e}"), Level::Error);
        }
        // The pane has surely changed while we were away.
        self.preview.cache.remove(&session);
        if self.preview.target_key().as_ref() == Some(&session) {
            self.preview.due = Some(self.now.mono);
        }
        self.dirty = true;
        fx.push(Effect::RefreshStatus);
        self.refresh_after_attach(&session.host, fx);
    }

    /// After an attach to another machine's session (whatever its end):
    /// ask that machine for a fresh answer, so that its list corrects
    /// itself (a session that ended or went while the row was stale).
    fn refresh_after_attach(&self, host: &HostId, fx: &mut Vec<Effect>) {
        if let HostId::Remote(name) = host {
            fx.push(Effect::Host(HostEffect::Send {
                host: name.clone(),
                cmd: HostCmd::Refresh,
            }));
        }
    }

    /// The name machine `host` is shown under: another machine's
    /// `[hosts.<name>]` name, this one's `[tui] machine_name`.
    pub fn label<'a>(&'a self, host: &'a HostId) -> &'a str {
        match host {
            HostId::Local => &self.settings.machine_name,
            HostId::Remote(name) => name,
        }
    }

    /// Whether a reload would take nothing from the user: no screen or
    /// dialog is open, no filter is being typed and no action is in flight
    /// (its answer would never be handled).
    fn can_reload(&self) -> bool {
        self.mode == Mode::Normal && self.actions.is_empty() && self.fatal.is_none()
    }

    /// What the next [`App`] takes over after an [`Effect::Reload`].
    pub fn carry(&self) -> Carry {
        Carry {
            selected: self.selected_session_key(),
            filter: self.filter.clone(),
            status_filter: self.status_filter,
            show_archived: self.show_archived,
            host_row: match self.selected_row() {
                Some(Row::Host { host, .. }) => Some(host.clone()),
                _ => None,
            },
            connect: None,
            note: None,
        }
    }

    /// Take over what [`App::carry`] kept (before the first status pass):
    /// the session selected then is selected again once it is listed.
    pub fn restore(&mut self, c: Carry) {
        self.filter = c.filter;
        self.status_filter = c.status_filter;
        self.show_archived = c.show_archived;
        self.select_on_appear = c.selected;
        self.select_host_on_appear = c.host_row;
        if let Some((text, level)) = c.note {
            self.flash(text, level);
        }
    }

    /// Quit: first the saves of the groups that actions still in flight
    /// would show (their answers are never handled after a quit; effects
    /// run in order, and the store finishes its queue at shutdown).
    fn quit(&mut self, fx: &mut Vec<Effect>) {
        self.quit_saves(fx);
        fx.push(Effect::Quit);
    }

    /// The oldest action in flight on `host` (the one its worker runs
    /// now): its label. Quiet ones (a fold stored) are left out.
    fn running_on(&self, host: &HostId) -> Option<String> {
        self.actions
            .iter()
            .filter(|(_, i)| i.host == *host && !i.quiet)
            .min_by_key(|(r, _)| **r)
            .map(|(_, i)| i.label.clone())
    }

    /// Attach to `session` (of its machine).
    fn attach(&mut self, session: SessionKey, fx: &mut Vec<Effect>) {
        fx.push(Effect::Attach(session));
    }

    fn flash(&mut self, text: String, level: Level) {
        let ttl = if level == Level::Error {
            FLASH_ERROR
        } else {
            FLASH_INFO
        };
        self.flash = Some(Flash {
            text,
            level,
            until: self.now.mono + ttl,
        });
        self.dirty = true;
    }

    fn title_of(&self, key: &SessionKey) -> String {
        self.session(key)
            .map(|s| s.title.clone())
            .unwrap_or_else(|| crate::core::util::short_id(&key.id).to_string())
    }

    // ----- rows and selection ---------------------------------------------

    fn rebuild(&mut self, key: Option<RowKey>, fallback: Fallback) {
        let old = self.selected;
        let rows = {
            let machines: Vec<rows::Machine<'_>> = self
                .worlds()
                .map(|w| rows::Machine {
                    host: &w.host,
                    label: self.label(&w.host),
                    sessions: &w.sessions,
                    groups: &w.groups,
                    collapsed: &w.collapsed,
                    folded: w.folded,
                })
                .collect();
            rows::build_machines(
                &machines,
                rows::Filters {
                    filter: &self.filter,
                    status: self.status_filter,
                    archived: self.show_archived,
                },
            )
        };
        self.rows = rows;
        let last = self.rows.len().saturating_sub(1);
        let appeared = self
            .select_on_appear
            .clone()
            .and_then(|k| self.find(&RowKey::Session(k)));
        let host_row = self
            .select_host_on_appear
            .clone()
            .and_then(|h| self.find(&RowKey::Host(h)));
        if let Some(i) = appeared {
            self.select_on_appear = None;
            self.selected = i;
        } else if let Some(i) = host_row {
            // (kept until this machine's first pass, which would select
            // the first session otherwise)
            if self.local.loaded {
                self.select_host_on_appear = None;
            }
            self.selected = i;
        } else if let Some(i) = key.as_ref().and_then(|k| self.find(k)) {
            self.selected = i;
        } else {
            self.selected = match fallback {
                Fallback::Clamp => self.clamp_within(old.min(last), key.as_ref()),
                Fallback::FirstSession => self.first_session_row().unwrap_or(0),
            };
        }
        self.ensure_visible();
        self.dirty = true;
    }

    /// Where the selection goes when the selected row (`lost`) is gone and
    /// row `i` took its index: `i`, unless that row is of another machine
    /// and the row before it is of the lost row's machine (Enter on the
    /// next machine's row "not connected" would start a login).
    fn clamp_within(&self, i: usize, lost: Option<&RowKey>) -> usize {
        let Some(host) = lost.map(|k| match k {
            RowKey::Host(h) | RowKey::Group(h, _) => h,
            RowKey::Session(s) => &s.host,
        }) else {
            return i;
        };
        let host_of = |i: usize| self.rows.get(i).map(Row::host);
        if i > 0 && host_of(i).is_some_and(|h| h != host) && host_of(i - 1) == Some(host) {
            i - 1
        } else {
            i
        }
    }

    fn first_session_row(&self) -> Option<usize> {
        self.rows
            .iter()
            .position(|r| matches!(r, Row::Session { .. }))
    }

    fn ensure_visible(&mut self) {
        let h = self.list_height().max(1);
        let len = self.rows.len();
        if self.selected >= len {
            self.selected = len.saturating_sub(1);
        }
        if len == 0 {
            self.scroll = 0;
            return;
        }
        // (in rows, but the list may also draw blank lines between
        // machines: see `rows::gap_above`)
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else {
            self.scroll = self.scroll.max(rows::top_for(&self.rows, self.selected, h));
        }
        self.scroll = self.scroll.min(rows::top_for(&self.rows, len - 1, h));
    }

    fn move_to(&mut self, i: usize) {
        let i = i.min(self.rows.len().saturating_sub(1));
        if i != self.selected {
            self.selected = i;
            self.dirty = true;
        }
        self.ensure_visible();
    }

    fn move_by(&mut self, delta: isize) {
        let i = self.selected.saturating_add_signed(delta);
        self.move_to(i);
    }

    // ----- status passes ----------------------------------------------------

    fn on_status(&mut self, host: HostId, u: StatusUpdate) {
        // The first pass of any machine selects the first session; later
        // ones keep the selection (also when it is another machine's row).
        // (rows shown from a cache do not count: a cache read before this
        // machine's first pass must not take its selection)
        let first = !self.worlds().any(|w| w.loaded && w.live());
        let key = self.selected_key();
        let local = host.is_local();
        // `-g` is a view of this machine only.
        let scope = if local {
            self.settings.scope_group.clone()
        } else {
            None
        };
        let show_archived = self.show_archived;
        // A machine the app does not know (never added, or removed while
        // its pass ran): nothing to show it in.
        let Some(w) = self.world_mut(&host) else {
            return;
        };
        if !apply_status(w, u, scope.as_deref(), show_archived, local) {
            return;
        }
        // Captures of sessions gone from that machine go too.
        let mut cache = std::mem::take(&mut self.preview.cache);
        if let Some(w) = self.world(&host) {
            let ids: HashSet<&str> = w.sessions.iter().map(|s| s.id.as_str()).collect();
            cache.retain(|k, _| k.host != host || ids.contains(k.id.as_str()));
        }
        self.preview.cache = cache;
        if first {
            self.rebuild(None, Fallback::FirstSession);
        } else {
            self.rebuild(key, Fallback::Clamp);
        }
        // New pane activity for the previewed session: capture soon.
        if self.preview.due.is_none() && !self.target_in_flight() {
            if let Some(target) = self.preview.target_key() {
                if self.preview_needs_capture(&target) {
                    self.preview.due = Some(self.now.mono);
                }
            }
        }
    }

    // ----- preview ----------------------------------------------------------

    /// Whether the cached capture of `key` may be out of date.
    fn preview_needs_capture(&self, key: &SessionKey) -> bool {
        let Some(w) = self.world(&key.host) else {
            return false;
        };
        let Some(s) = w.session(&key.id) else {
            return false;
        };
        let Some(lines) = self.preview_lines() else {
            return false;
        };
        let pane = w.pane(s);
        if pane.is_none() && !s.status.is_live() {
            // Ended: nothing to capture, but the lines recorded when it
            // ended can be shown (fetched once per death).
            return w.last_death(s).is_some_and(|d| {
                self.preview
                    .cache
                    .get(key)
                    .is_none_or(|e| !e.recorded || e.captured_at_ms < d.detected_at)
            });
        }
        let activity = pane.map_or(0, |p| p.activity);
        // The activity stamp comes from the last status pass, so it lags by
        // up to one interval: a pane active in the last few seconds is
        // assumed to still be changing. (Another machine's stamp is of its
        // own clock.)
        let recent = activity > 0 && self.now_for(&key.host) - activity * 1000 < PREVIEW_ACTIVE_MS;
        let fresh = self.preview.cache.get(key).is_some_and(|e| {
            e.error.is_none()
                && e.requested >= lines
                && activity > 0
                && e.activity == activity
                && e.captured_at_ms >= (activity + 1) * 1000
        });
        recent || !fresh
    }

    /// Schedule the next refresh check after a capture (or a skipped one).
    fn schedule_refresh(&mut self) {
        self.preview.due = None;
        let Some(key) = self.preview.target_key() else {
            return;
        };
        let Some(w) = self.world(&key.host) else {
            return;
        };
        let Some(s) = w.session(&key.id) else {
            return;
        };
        let Some(p) = w.pane(s).filter(|p| !p.dead) else {
            return;
        };
        let activity_ms = p.activity * 1000;
        let recent = self.now_for(&key.host) - activity_ms < PREVIEW_ACTIVE_MS;
        let incomplete = self
            .preview
            .cache
            .get(&key)
            .is_some_and(|e| e.captured_at_ms < activity_ms + 1000);
        if recent || incomplete {
            let period = if key.host.is_local() {
                PREVIEW_REFRESH
            } else {
                REMOTE_PREVIEW_GAP
            };
            self.preview.due = Some(self.now.mono + period);
        }
    }

    fn sync_preview(&mut self, fx: &mut Vec<Effect>) {
        let target = self.selected_session_key();
        if self.preview_lines().is_none() {
            self.preview.set_target(target);
            self.preview.due = None;
            return;
        }
        if target != self.preview.target_key() {
            self.preview.set_target(target);
            self.preview.due = self
                .preview
                .target
                .as_ref()
                .map(|_| self.now.mono + PREVIEW_DEBOUNCE);
        }
        let now = self.now.mono;
        let lost = self.preview.in_flight.len();
        self.preview.in_flight.retain(|_, (_, since)| {
            now.saturating_duration_since(*since) < PREVIEW_IN_FLIGHT_TIMEOUT
        });
        if self.preview.in_flight.len() != lost {
            self.preview.due = Some(now);
        }
        let due = self.preview.due.is_some_and(|d| d <= self.now.mono);
        if !due || self.target_in_flight() {
            return;
        }
        self.preview.due = None;
        let Some(key) = self.preview.target_key() else {
            return;
        };
        // Never while that machine is not connected (its cached capture,
        // or a line saying so, is shown): the next state refreshes it.
        if !self.world(&key.host).is_some_and(World::live) {
            return;
        }
        if !self.preview_needs_capture(&key) {
            self.schedule_refresh();
            return;
        }
        if !key.host.is_local() {
            // At most once per gap per session of another machine.
            let now = self.now.mono;
            self.preview
                .remote_asked
                .retain(|_, t| now.saturating_duration_since(*t) < REMOTE_PREVIEW_GAP);
            if let Some(t) = self.preview.remote_asked.get(&key) {
                self.preview.due = Some(*t + REMOTE_PREVIEW_GAP);
                return;
            }
            self.preview.remote_asked.insert(key.clone(), now);
        }
        let Some(w) = self.world(&key.host) else {
            return;
        };
        let (Some(s), Some(lines)) = (w.session(&key.id), self.preview_lines()) else {
            return;
        };
        let activity = w.pane(s).map_or(0, |p| p.activity);
        fx.push(Effect::Capture(CaptureRequest {
            host: key.host.clone(),
            id: key.id.clone(),
            tmux_session: s.tmux_session.clone(),
            lines,
            activity,
        }));
        let host = key.host.clone();
        self.preview.in_flight.insert(host, (key, self.now.mono));
    }

    /// A capture of the previewed session's machine is in flight (its
    /// answer comes first).
    fn target_in_flight(&self) -> bool {
        self.preview
            .target_key()
            .is_some_and(|k| self.preview.in_flight.contains_key(&k.host))
    }

    fn on_preview(&mut self, host: HostId, p: PreviewUpdate) {
        let key = SessionKey::new(host, p.id);
        // Only the reply to the capture in flight ends it (a late one of
        // another session, or of a machine that went away, does not).
        if self
            .preview
            .in_flight
            .get(&key.host)
            .is_some_and(|(k, _)| *k == key)
        {
            self.preview.in_flight.remove(&key.host);
        }
        // Another machine's answer does not say whether its lines were
        // recorded when the session ended: they were when it has no pane
        // (an answer "not running" is as final: none were recorded; an
        // error is asked again).
        let recorded = p.recorded
            || (!key.host.is_local()
                && !matches!(p.result, Err(PreviewError::Failed(_)))
                && self.world(&key.host).is_some_and(|w| {
                    w.session(&key.id)
                        .is_some_and(|s| w.pane(s).is_none_or(|pn| pn.dead))
                }));
        let retry = !key.host.is_local() && matches!(p.result, Err(PreviewError::Failed(_)));
        let (lines, error) = match p.result {
            Ok(l) => (l, None),
            Err(e) => (Vec::new(), Some(e)),
        };
        let target = self.preview.target_key();
        let is_target = target.as_ref() == Some(&key);
        let captured_at_ms = self.capture_time_there(&key.host, p.captured_at_ms);
        // (a capture of a machine no longer known is not kept)
        if self.world(&key.host).is_some() {
            self.preview.cache.insert(
                key,
                PreviewEntry {
                    lines,
                    error,
                    activity: p.activity,
                    captured_at_ms,
                    requested: p.lines,
                    recorded,
                },
            );
        }
        if self.preview.cache.len() > PREVIEW_CACHE_MAX {
            let keep = target;
            let oldest = self
                .preview
                .cache
                .iter()
                .filter(|(k, _)| Some(*k) != keep.as_ref())
                .min_by_key(|(_, e)| e.captured_at_ms)
                .map(|(k, _)| k.clone());
            if let Some(k) = oldest {
                self.preview.cache.remove(&k);
            }
        }
        if is_target {
            self.dirty = true;
            self.schedule_refresh();
            if retry && self.preview.due.is_none() {
                // (a failed capture there: again, once a gap has passed)
                self.preview.due = Some(self.now.mono + REMOTE_PREVIEW_GAP);
            }
        } else if self.preview.target.is_some() && self.preview.due.is_none() {
            // The selection moved on while capturing (and has settled).
            self.preview.due = Some(self.now.mono);
        }
    }

    /// A capture time taken with this machine's clock (`at_ms`), in machine
    /// `host`'s clock (shifted by its offset when one is applied), so that
    /// it compares with that machine's pane activity and death times.
    fn capture_time_there(&self, host: &HostId, at_ms: i64) -> i64 {
        let shift = self.now_for(host).saturating_sub(self.now.wall_ms);
        at_ms.saturating_add(shift)
    }

    // ----- actions ------------------------------------------------------------

    /// Send `action` to the action worker for machine `host`; `pending`
    /// (a session id of `host`, and what is being done to it) marks that
    /// session busy until the outcome arrives.
    fn run(
        &mut self,
        host: &HostId,
        action: Action,
        label: String,
        pending: Option<(&str, &str)>,
        fx: &mut Vec<Effect>,
    ) -> u64 {
        let req = self.next_req;
        self.next_req += 1;
        let quiet = matches!(action, Action::SetCollapsed { .. });
        let deleted_group = match &action {
            Action::DeleteGroup(g) => Some(g.clone()),
            _ => None,
        };
        let renamed_group = match &action {
            Action::RenameGroup { from, to } => Some((from.clone(), to.clone())),
            _ => None,
        };
        let follow = remote::Follow::of(host, &action, |g| {
            self.world(host).is_some_and(|w| {
                w.all_sessions.iter().any(|s| s.group.as_deref() == Some(g))
                    || w.link.as_ref().is_some_and(|l| {
                        l.all_groups
                            .iter()
                            .any(|c| c.name == g && c.sessions + c.archived > 0)
                    })
            })
        });
        let recover = matches!(action, Action::Recover { .. });
        let recover_here = host.is_local() && self.hosts_shown() && recover;
        let shown = self.shown_groups(host);
        let session = pending.map(|(id, _)| SessionKey::new(host.clone(), id));
        // (one action worker per machine: this one waits for that one)
        let behind = if quiet { None } else { self.running_on(host) };
        if let Some((id, what)) = pending {
            if let Some(w) = self.world_mut(host) {
                w.pending.insert(id.to_string(), what.to_string());
            }
        }
        self.actions.insert(
            req,
            InFlight {
                host: host.clone(),
                label,
                session,
                quiet,
                deleted_group,
                renamed_group,
                follow,
                recover_here,
                recover,
            },
        );
        fx.push(Effect::Run(ActionRequest {
            req,
            host: host.clone(),
            action,
            shown,
        }));
        if let Some(label) = behind {
            self.flash(
                format!("queued{} behind {label}", on_machine(host)),
                Level::Info,
            );
        }
        self.dirty = true;
        req
    }

    fn on_action_done(&mut self, o: ActionOutcome, fx: &mut Vec<Effect>) {
        let info = self.actions.remove(&o.req);
        if let Some(key) = info.as_ref().and_then(|i| i.session.as_ref()) {
            if let Some(w) = self.world_mut(&key.host) {
                w.pending.remove(&key.id);
            }
        }
        let label = info
            .as_ref()
            .map(|i| i.label.clone())
            .unwrap_or_else(|| "action".into());
        let quiet = info.as_ref().is_some_and(|i| i.quiet);
        // Another machine: its watcher answers afresh at once, whatever the
        // outcome (the list follows, and after an error shows the truth).
        let remote_host = info
            .as_ref()
            .map(|i| i.host.clone())
            .filter(|h| !h.is_local() && self.world(h).is_some());
        // A failure that may have been carried out: what it would show
        // stays shown (as at a quit), so the list its text points to can
        // show it.
        let failure = o.result.as_ref().err().map(|e| {
            let note = info
                .as_ref()
                .filter(|_| e.maybe_done)
                .and_then(|i| Some((i.host.clone(), i.follow.clone()?)))
                .and_then(|(h, f)| self.follow_groups(&h, &f, false, fx));
            match note {
                Some(note) => format!("{e} ({note})"),
                None => e.to_string(),
            }
        });
        let mut shown_in_dialog = false;
        if let Mode::Dialog(d) = &mut self.mode {
            if d.busy() == Some(o.req) {
                match &o.result {
                    Ok(_) => self.mode = Mode::Normal,
                    // A new session or fork that may have been made: Enter
                    // in a dialog still filled would make a second one
                    // (the title taken, there it becomes `…-2`). The
                    // others are safe to send again.
                    Err(e) if e.maybe_done && matches!(d, Dialog::New(_) | Dialog::Fork(_)) => {
                        self.mode = Mode::Normal;
                    }
                    Err(_) => {
                        d.fail(failure.clone().unwrap_or_default());
                        shown_in_dialog = true;
                    }
                }
            }
        }
        match o.result {
            Ok(mut ok) => {
                if info.as_ref().is_some_and(|i| i.recover_here) {
                    ok.message = ok.message.map(|m| remote::name_recover_here(&m));
                }
                if let Some((h, f)) = info
                    .as_ref()
                    .and_then(|i| Some((i.host.clone(), i.follow.clone()?)))
                {
                    if let Some(note) = self.follow_groups(&h, &f, true, fx) {
                        ok.message = Some(match ok.message.take() {
                            Some(m) => format!("{m} ({note})"),
                            None => note,
                        });
                    }
                }
                // The machine the action ran on; an outcome nothing asked
                // for (or for a machine no longer known) selects and
                // attaches nothing.
                let host = info
                    .as_ref()
                    .map(|i| i.host.clone())
                    .filter(|h| self.world(h).is_some());
                if let (Some(h), Some((from, to))) =
                    (&host, info.as_ref().and_then(|i| i.renamed_group.clone()))
                {
                    self.group_renamed(h, from, to, fx);
                }
                if let (Some(h), Some(g)) = (&host, info.and_then(|i| i.deleted_group)) {
                    // Gone: a group created later under the same name
                    // starts from its own stored state.
                    let unfolded = self.world_mut(h).is_some_and(|w| {
                        w.known_groups.remove(&g);
                        w.collapsed.remove(&Some(g))
                    });
                    if unfolded {
                        // (another machine's: stored by name, not with
                        // the group)
                        self.save_view(h, fx);
                        self.rebuild(self.selected_key(), Fallback::Clamp);
                    }
                }
                if let (Some(h), Some(id)) = (&host, ok.select) {
                    self.select_on_appear = Some(SessionKey::new(h.clone(), id));
                }
                if let Some(m) = ok.message {
                    let level = if ok.warning { Level::Error } else { Level::Ok };
                    self.flash(m, level);
                }
                if let (Some(h), Some(id)) = (host, ok.attach) {
                    // Only while the user still looks at it: a start that
                    // finished late must not take the terminal from a
                    // prompt, the filter or another row (what they type
                    // would go to the agent).
                    // Nor for a machine no longer live (disconnected or
                    // lost meanwhile): the attach could only fail.
                    let key = SessionKey::new(h, id);
                    let started =
                        format!("'{}'{} started", self.title_of(&key), on_machine(&key.host));
                    if let Some(why) = self.not_live(&key.host) {
                        self.flash(format!("{started}; {why}"), Level::Info);
                    } else if self.mode == Mode::Normal
                        && self.selected_session_key().as_ref() == Some(&key)
                    {
                        self.attach(key, fx);
                    } else {
                        self.flash(format!("{started}; Enter attaches"), Level::Info);
                    }
                }
            }
            Err(_) => {
                if let (false, Some(text)) = (shown_in_dialog, failure) {
                    self.flash(format!("{label} failed: {text}"), Level::Error);
                }
            }
        }
        if let Some(h) = &remote_host {
            remote::send(h, HostCmd::Refresh, fx);
        } else if !quiet {
            fx.push(Effect::RefreshStatus);
        }
        self.dirty = true;
    }

    /// The per-session busy guard: while an action on session `key` is in
    /// flight, a second one (a double key press, `s` then Enter, …) would
    /// only fail or race it. Says so and returns true in that case.
    fn refuse_if_busy(&mut self, key: &SessionKey) -> bool {
        let Some(text) = self.busy_message(key) else {
            return false;
        };
        self.flash(text, Level::Info);
        true
    }

    fn session_action(
        &mut self,
        make: fn(String) -> Action,
        verb: &str,
        ing: &str,
        fx: &mut Vec<Effect>,
    ) {
        if self.refuse_if_not_live_selected() {
            return;
        }
        let (Some(key), Some(s)) = (self.selected_session_key(), self.selected_session()) else {
            self.flash("select a session first".into(), Level::Info);
            return;
        };
        let title = s.title.clone();
        if self.refuse_if_busy(&key) {
            return;
        }
        self.run(
            &key.host,
            make(key.id.clone()),
            format!("{verb} {title}"),
            Some((&key.id, ing)),
            fx,
        );
    }

    // ----- keys -----------------------------------------------------------------

    fn on_key(&mut self, k: KeyEvent, fx: &mut Vec<Effect>) {
        if k.kind == KeyEventKind::Release {
            return;
        }
        // The quit of every screen (`quit_anywhere`, by default ctrl+c),
        // except while the keybinding screen waits for a key to bind.
        let capturing = matches!(
            &self.mode,
            Mode::Keys(v) if matches!(v.state, KeysState::Capture { .. })
        );
        if !capturing
            && self.keymap.lookup(Scope::Everywhere, Key::from_event(&k)) == Some(Cmd::QuitAnywhere)
        {
            self.quit(fx);
            return;
        }
        self.dirty = true;
        match std::mem::replace(&mut self.mode, Mode::Normal) {
            Mode::Normal => self.key_normal(k, fx),
            Mode::Keys(v) => self.key_keys(k, v, fx),
            Mode::Notify(v) => self.key_notify(k, v, fx),
            Mode::Filter(input) => self.key_filter(k, input),
            Mode::Dialog(d) => self.key_dialog(k, d, fx),
        }
    }

    fn on_paste(&mut self, text: &str) {
        match &mut self.mode {
            Mode::Filter(input) => {
                input.insert_str(text);
                self.filter = input.value().to_string();
                self.rebuild(self.selected_key(), Fallback::FirstSession);
            }
            Mode::Dialog(Dialog::New(f)) if f.busy.is_none() => {
                match f.focus {
                    NewField::Path => f.path.insert_str(text),
                    NewField::Title => f.title.insert_str(text),
                    NewField::Group => f.group.insert_str(text),
                    _ => {}
                }
                f.error = None;
            }
            Mode::Dialog(Dialog::Fork(f)) if f.busy.is_none() => {
                match f.focus {
                    ForkField::Title => f.title.insert_str(text),
                    ForkField::Group => f.group.insert_str(text),
                    ForkField::Start => {}
                }
                f.error = None;
            }
            Mode::Dialog(
                Dialog::Rename(p)
                | Dialog::Move(p)
                | Dialog::RenameGroup(p)
                | Dialog::RenameMachine(p),
            ) if p.busy.is_none() => {
                p.input.insert_str(text);
                p.error = None;
            }
            _ => {}
        }
        self.dirty = true;
    }

    fn key_normal(&mut self, k: KeyEvent, fx: &mut Vec<Effect>) {
        if let Some(cmd) = self.keymap.lookup(Scope::List, Key::from_event(&k)) {
            self.run_cmd(cmd, fx);
        }
    }

    /// What a main-screen action does.
    fn run_cmd(&mut self, cmd: Cmd, fx: &mut Vec<Effect>) {
        let page = isize::try_from(self.list_height().max(1)).unwrap_or(1);
        match cmd {
            Cmd::Down => self.move_by(1),
            Cmd::Up => self.move_by(-1),
            Cmd::Top => self.move_to(0),
            Cmd::Bottom => self.move_to(usize::MAX),
            Cmd::PageDown => self.move_by(page),
            Cmd::PageUp => self.move_by(-page),
            Cmd::HalfPageDown => self.move_by((page / 2).max(1)),
            Cmd::HalfPageUp => self.move_by(-(page / 2).max(1)),
            Cmd::Collapse => self.collapse_selected(fx),
            Cmd::Expand => self.expand_selected(fx),
            Cmd::ToggleGroup => self.toggle_selected_group(fx),
            Cmd::Attach => self.enter(fx),
            Cmd::New => self.open_new(None),
            Cmd::NewChild if self.refuse_if_not_live_selected() => {}
            Cmd::NewChild => match self.selected_session() {
                Some(s) => {
                    let parent = (s.id.clone(), s.title.clone());
                    self.open_new(Some(parent));
                }
                None => self.flash(
                    "select the session that should be the parent".into(),
                    Level::Info,
                ),
            },
            Cmd::Fork => self.quick_fork(fx),
            Cmd::ForkOptions => self.open_fork(),
            Cmd::ToggleArchived => self.toggle_archived(),
            Cmd::Recover => self.open_recover(),
            Cmd::Start => self.session_action(Action::Start, "start", "starting", fx),
            Cmd::Stop => self.session_action(Action::Stop, "stop", "stopping", fx),
            Cmd::Restart => {
                self.session_action(Action::Restart, "restart", "restarting", fx);
            }
            Cmd::Ack => self.session_action(Action::Ack, "acknowledge", "ack", fx),
            Cmd::Delete => self.open_delete(),
            Cmd::Rename => self.open_rename(),
            Cmd::Move => self.open_move(),
            Cmd::CopyName => match self.selected_session() {
                // the tmux session name, not the title: unique, and every
                // command (and `tmux` itself) finds the session by it
                Some(s) => fx.push(Effect::Copy(s.tmux_session.clone())),
                None => self.flash("select a session first".into(), Level::Info),
            },
            Cmd::Filter => self.mode = Mode::Filter(TextInput::new(&self.filter)),
            Cmd::NextStatus => self.cycle_status(1),
            Cmd::PrevStatus => self.cycle_status(STATUS_CYCLE.len() - 1),
            Cmd::Keys => self.mode = Mode::Keys(KeysView::default()),
            Cmd::Notify => self.mode = Mode::Notify(NotifyView::default()),
            Cmd::NextWaiting => self.jump_waiting(fx),
            Cmd::ClearFilters => {
                if self.filtering() {
                    self.filter.clear();
                    self.status_filter = None;
                    self.rebuild(self.selected_key(), Fallback::FirstSession);
                }
            }
            Cmd::Quit => self.quit(fx),
            Cmd::Connect => self.connect_selected(fx),
            Cmd::HostGroups => self.open_picker_selected(),
            // the filter input's actions (see key_filter), every screen's
            // (see on_key)
            Cmd::FilterDown
            | Cmd::FilterUp
            | Cmd::FilterKeep
            | Cmd::FilterClear
            | Cmd::QuitAnywhere => {}
        }
    }

    fn toggle_archived(&mut self) {
        self.show_archived = !self.show_archived;
        let n = self
            .worlds()
            .flat_map(|w| w.all_sessions.iter())
            .filter(|s| s.archived_at.is_some())
            .count();
        // (the key before the lists change: a row's index is into them)
        let key = self.selected_key();
        self.refilter();
        self.rebuild(key, Fallback::Clamp);
        let text = if self.show_archived {
            format!("showing archived sessions ({n})")
        } else {
            "archived sessions hidden".to_string()
        };
        self.flash(text, Level::Info);
    }

    /// Key `v`: confirm, then restart what `recover` would restart (on
    /// every machine that has some).
    fn open_recover(&mut self) {
        self.open_recover_everywhere();
    }

    fn cycle_status(&mut self, step: usize) {
        let pos = STATUS_CYCLE
            .iter()
            .position(|s| *s == self.status_filter)
            .unwrap_or(0);
        self.status_filter = STATUS_CYCLE[(pos + step) % STATUS_CYCLE.len()];
        self.rebuild(self.selected_key(), Fallback::FirstSession);
    }

    fn key_filter(&mut self, k: KeyEvent, mut input: TextInput) {
        match self.keymap.lookup(Scope::Filter, Key::from_event(&k)) {
            Some(Cmd::FilterClear) => {
                self.filter.clear();
                self.rebuild(self.selected_key(), Fallback::FirstSession);
                return;
            }
            Some(Cmd::FilterKeep) => return, // keep the filter, back to normal mode
            Some(Cmd::FilterDown) => self.move_by(1),
            Some(Cmd::FilterUp) => self.move_by(-1),
            _ => {
                input.handle(k);
                if input.value() != self.filter {
                    self.filter = input.value().to_string();
                    self.rebuild(self.selected_key(), Fallback::FirstSession);
                }
            }
        }
        self.mode = Mode::Filter(input);
    }

    // ----- the keybinding screen ------------------------------------------------

    fn key_keys(&mut self, k: KeyEvent, mut v: KeysView, fx: &mut Vec<Effect>) {
        let key = Key::from_event(&k);
        let cmd = v.cmd();
        match v.state {
            KeysState::Browse => {
                v.notice = None;
                // (over the actions listed: those for other machines only
                // with some in `[hosts]`)
                let shown: Vec<usize> = (0..keys::ACTIONS.len())
                    .filter(|i| self.action_listed(keys::ACTIONS[*i].cmd))
                    .collect();
                let last = shown.len().saturating_sub(1);
                let at = shown.iter().position(|i| *i >= v.selected).unwrap_or(last);
                let mut go = |pos: usize| {
                    if let Some(i) = shown.get(pos.min(last)) {
                        v.selected = *i;
                    }
                };
                match keys::screen_cmd(key) {
                    Some(ScreenCmd::Close) => return,
                    Some(ScreenCmd::Up) => go(at.saturating_sub(1)),
                    Some(ScreenCmd::Down) => go(at + 1),
                    Some(ScreenCmd::PageUp) => go(at.saturating_sub(KEYS_PAGE)),
                    Some(ScreenCmd::PageDown) => go(at + KEYS_PAGE),
                    Some(ScreenCmd::Top) => go(0),
                    Some(ScreenCmd::Bottom) => go(last),
                    Some(ScreenCmd::Set) => v.state = KeysState::Capture { add: false },
                    Some(ScreenCmd::Add) => v.state = KeysState::Capture { add: true },
                    Some(ScreenCmd::Unbind) => self.keys_unbind(&mut v, cmd, fx),
                    Some(ScreenCmd::Reset) => self.keys_reset(&mut v, cmd, fx),
                    Some(ScreenCmd::ResetAll) => v.state = KeysState::ResetAll,
                    // the key that opened the screen closes it too (to bind
                    // that key, Enter first)
                    None if self.keymap.lookup(Scope::List, key) == Some(Cmd::Keys) => return,
                    // any other key: bound to the selected action, as if
                    // after Enter (asks when another action has it)
                    None if key.supported() => self.keys_capture(&mut v, cmd, key, false, fx),
                    None => {}
                }
            }
            KeysState::Capture { add } => {
                v.state = KeysState::Browse;
                if keys::is_capture_cancel(key) {
                    v.notice = Some(("cancelled: nothing changed".into(), Level::Info));
                } else {
                    self.keys_capture(&mut v, cmd, key, add, fx);
                }
            }
            KeysState::Conflict {
                key: taken,
                add,
                owner,
            } => {
                if keys::is_yes(key) {
                    v.state = KeysState::Browse;
                    self.keys_take(&mut v, (cmd, add), taken, owner, fx);
                } else if keys::is_no(key) {
                    v.state = KeysState::Browse;
                    v.notice = Some((
                        format!(
                            "{} stays with {}: nothing changed",
                            taken.label(),
                            owner.label()
                        ),
                        Level::Info,
                    ));
                }
            }
            KeysState::ResetAll => {
                if keys::is_yes(key) {
                    v.state = KeysState::Browse;
                    let all: Vec<(Cmd, Option<Vec<Key>>)> = Cmd::all()
                        .filter(|c| self.keymap.config_value(*c).is_some())
                        .map(|c| (c, None))
                        .collect();
                    if all.is_empty() {
                        v.notice = Some(("every key already has its default".into(), Level::Info));
                    } else {
                        self.apply_keys(&all, fx);
                        v.notice = Some(("every key is back to its default".into(), Level::Ok));
                    }
                } else if keys::is_no(key) {
                    v.state = KeysState::Browse;
                    v.notice = Some(("nothing changed".into(), Level::Info));
                }
            }
        }
        self.mode = Mode::Keys(v);
    }

    /// The keys of an action as the screen lists them ("j ↓ ^n", "unbound").
    fn keys_text(&self, cmd: Cmd) -> String {
        let ks = self.keymap.keys(cmd);
        if ks.is_empty() {
            "unbound".into()
        } else {
            ks.iter().map(|k| k.label()).collect::<Vec<_>>().join(" ")
        }
    }

    /// A captured key for `cmd`: bind it, refuse it, or ask about the
    /// action that has it.
    fn keys_capture(
        &mut self,
        v: &mut KeysView,
        cmd: Cmd,
        key: Key,
        add: bool,
        fx: &mut Vec<Effect>,
    ) {
        let name = key.label();
        if !key.supported() {
            v.notice = Some((format!("{name} cannot be bound"), Level::Error));
            return;
        }
        if cmd.scope() == Scope::Everywhere && !key.fits_everywhere() {
            v.notice = Some((
                format!(
                    "{name} is needed by the screens and text fields: pick a key with \
                     ctrl/alt or a function key"
                ),
                Level::Error,
            ));
            return;
        }
        if cmd.scope() == Scope::Filter && key.is_printable() {
            v.notice = Some((
                format!(
                    "{name} would be typed into the filter: pick a named key or one with ctrl/alt"
                ),
                Level::Error,
            ));
            return;
        }
        let current = self.keymap.keys(cmd).to_vec();
        match self.keymap.owner(cmd.scope(), key) {
            Some(owner) if owner != cmd => {
                if owner.required() && self.keymap.keys(owner) == [key] {
                    v.notice = Some((
                        format!(
                            "{name} is the only key of '{}', which cannot be unbound",
                            owner.label()
                        ),
                        Level::Error,
                    ));
                } else {
                    v.state = KeysState::Conflict { key, add, owner };
                }
            }
            Some(_) if add || current.len() == 1 => {
                v.notice = Some((format!("{name} already does this"), Level::Info));
            }
            _ => {
                let mut new = if add { current } else { Vec::new() };
                new.push(key);
                self.apply_keys(&[(cmd, Some(new))], fx);
                v.notice = Some((
                    format!("{}: {}", cmd.label(), self.keys_text(cmd)),
                    Level::Ok,
                ));
            }
        }
    }

    /// Conflict answered yes: `key` moves from `owner` to `cmd`.
    fn keys_take(
        &mut self,
        v: &mut KeysView,
        (cmd, add): (Cmd, bool),
        key: Key,
        owner: Cmd,
        fx: &mut Vec<Effect>,
    ) {
        let rest: Vec<Key> = self
            .keymap
            .keys(owner)
            .iter()
            .copied()
            .filter(|k| *k != key)
            .collect();
        let unbound = rest.is_empty();
        let mut new = if add {
            self.keymap.keys(cmd).to_vec()
        } else {
            Vec::new()
        };
        new.push(key);
        self.apply_keys(&[(owner, Some(rest)), (cmd, Some(new))], fx);
        let mut text = format!(
            "{} moved from {} to {}",
            key.label(),
            owner.label(),
            cmd.label()
        );
        if unbound {
            text.push_str(&format!(" ({} is unbound now)", owner.label()));
        }
        v.notice = Some((text, Level::Ok));
    }

    fn keys_unbind(&mut self, v: &mut KeysView, cmd: Cmd, fx: &mut Vec<Effect>) {
        if cmd.required() {
            v.notice = Some((
                format!("'{}' cannot be unbound (rebind it instead)", cmd.label()),
                Level::Error,
            ));
        } else if self.keymap.keys(cmd).is_empty() && self.keymap.config_value(cmd) == Some(vec![])
        {
            v.notice = Some((format!("'{}' is unbound already", cmd.label()), Level::Info));
        } else {
            self.apply_keys(&[(cmd, Some(Vec::new()))], fx);
            v.notice = Some((
                format!("'{}' is unbound: no key, no hint", cmd.label()),
                Level::Ok,
            ));
        }
    }

    fn keys_reset(&mut self, v: &mut KeysView, cmd: Cmd, fx: &mut Vec<Effect>) {
        // A default key another action uses now: resetting would make a
        // conflict, so that action has to give it up first.
        let taken = cmd.defaults().into_iter().find_map(|k| {
            self.keymap
                .lookup(cmd.scope(), k)
                .filter(|o| *o != cmd)
                .map(|o| (k, o))
        });
        if let Some((k, owner)) = taken {
            v.notice = Some((
                format!(
                    "cannot reset '{}': {} is bound to '{}' (rebind that first)",
                    cmd.label(),
                    k.label(),
                    owner.label()
                ),
                Level::Error,
            ));
        } else if self.keymap.config_value(cmd).is_none() {
            v.notice = Some((
                format!("'{}' has its default keys", cmd.label()),
                Level::Info,
            ));
        } else {
            self.apply_keys(&[(cmd, None)], fx);
            v.notice = Some((
                format!("{}: back to {}", cmd.label(), self.keys_text(cmd)),
                Level::Ok,
            ));
        }
    }

    /// Change bindings (`None`: back to the default) and save every change
    /// not saved yet.
    fn apply_keys(&mut self, changes: &[(Cmd, Option<Vec<Key>>)], fx: &mut Vec<Effect>) {
        for (cmd, keys) in changes {
            match keys {
                Some(k) => self.keymap.set(*cmd, k.clone()),
                None => self.keymap.reset(*cmd),
            }
            if !self.keys_dirty.contains(cmd) {
                self.keys_dirty.push(*cmd);
            }
        }
        let edits = self
            .keys_dirty
            .iter()
            .map(|c| (c.id().to_string(), self.keymap.config_value(*c)))
            .collect();
        fx.push(Effect::SaveKeys(edits));
        self.dirty = true;
    }

    fn on_keys_saved(&mut self, edits: &[KeyEdit], result: Result<String, String>) {
        let (text, level) = match result {
            Ok(path) => {
                let keymap = &self.keymap;
                self.keys_dirty.retain(|c| {
                    !edits
                        .iter()
                        .any(|(id, v)| id == c.id() && *v == keymap.config_value(*c))
                });
                (format!("saved to {path}"), Level::Ok)
            }
            Err(e) => (format!("keys not saved: {e}"), Level::Error),
        };
        match &mut self.mode {
            Mode::Keys(v) => {
                v.notice = Some(match v.notice.take() {
                    Some((old, Level::Ok)) if level == Level::Ok => {
                        (format!("{old} · {text}"), level)
                    }
                    _ => (text, level),
                });
            }
            _ => self.flash(text, level),
        }
        self.dirty = true;
    }

    // ----- the notification screen ----------------------------------------------

    fn key_notify(&mut self, k: KeyEvent, mut v: NotifyView, fx: &mut Vec<Effect>) {
        let key = Key::from_event(&k);
        let last = NotifyRow::ALL.len() - 1;
        let row = v.row();
        let is = |names: &[&str]| keys::matches_any(key, names);
        if is(&["esc", "q"]) || self.keymap.lookup(Scope::List, key) == Some(Cmd::Notify) {
            // a sound still playing goes with the screen
            fx.push(Effect::StopSound);
            return;
        }
        if is(&["up", "k", "ctrl+p"]) {
            v.selected = v.selected.saturating_sub(1);
            v.notice = None;
        } else if is(&["down", "j", "ctrl+n"]) {
            v.selected = (v.selected + 1).min(last);
            v.notice = None;
        } else if is(&["home", "g"]) {
            v.selected = 0;
            v.notice = None;
        } else if is(&["end", "G"]) {
            v.selected = last;
            v.notice = None;
        } else if is(&["left", "h"]) {
            self.notify_step(&mut v, row, -1, fx);
        } else if is(&["right", "l"]) {
            self.notify_step(&mut v, row, 1, fx);
        } else if is(&["enter", "space"]) {
            match row {
                NotifyRow::Sound | NotifyRow::InputSound | NotifyRow::Volume => {
                    self.notify_play(&mut v, row, fx);
                }
                _ => self.notify_step(&mut v, row, 1, fx),
            }
        } else if is(&["t"]) {
            let event = row.event();
            if self.notify.desktop || self.notify.sound_for(event).is_some() {
                fx.push(Effect::TestNotify(event));
                v.notice = Some((format!("test notification: {event}"), Level::Info));
            } else {
                v.notice = Some((
                    format!("nothing to show for {event}: pick a sound or turn the popup on"),
                    Level::Info,
                ));
            }
        }
        self.mode = Mode::Notify(v);
    }

    /// The values a sound row cycles through: `None` (the input sound
    /// follows the done sound), `Some("")` (none), the value the config
    /// file had if it names no listed sound (a file), then the sounds.
    pub fn notify_sound_choices(&self, row: NotifyRow) -> Vec<Option<String>> {
        let mut out: Vec<Option<String>> = Vec::new();
        let original = match row {
            NotifyRow::InputSound => {
                out.push(None);
                self.settings.notify.input_sound.clone()
            }
            _ => Some(self.settings.notify.sound.clone()),
        };
        out.push(Some(String::new()));
        if let Some(o) = original.filter(|o| !o.is_empty() && !self.settings.sounds.contains(o)) {
            out.push(Some(o));
        }
        out.extend(self.settings.sounds.iter().cloned().map(Some));
        out
    }

    /// The value a sound row shows.
    pub fn notify_sound_label(value: Option<&str>) -> String {
        match value {
            None => "same as done".into(),
            Some("") => "none".into(),
            Some(s) => s.to_string(),
        }
    }

    fn notify_sound(&self, row: NotifyRow) -> Option<String> {
        match row {
            NotifyRow::InputSound => self.notify.input_sound.clone(),
            _ => Some(self.notify.sound.clone()),
        }
    }

    /// The volumes the screen offers (the configured one too).
    pub fn notify_volumes(&self) -> Vec<u32> {
        let mut v = NOTIFY_VOLUMES.to_vec();
        if !v.contains(&self.notify.volume) {
            v.push(self.notify.volume);
            v.sort_unstable();
        }
        v
    }

    /// The sound a row plays: its own; the volume row's is the done sound,
    /// else the input sound.
    fn notify_row_sound(&self, row: NotifyRow) -> Option<String> {
        let n = &self.notify;
        match row {
            NotifyRow::Volume => n
                .sound_for(NotifyEvent::Done)
                .or_else(|| n.sound_for(NotifyEvent::Input)),
            _ => n.sound_for(row.event()),
        }
        .map(str::to_string)
    }

    /// The timeouts the screen offers (the configured one too).
    pub fn notify_timeouts(&self) -> Vec<u64> {
        let mut t = NOTIFY_TIMEOUTS.to_vec();
        if !t.contains(&self.notify.timeout_ms) {
            t.push(self.notify.timeout_ms);
            t.sort_unstable();
        }
        t
    }

    /// ←/→ (`by` -1/1) on a row: the previous/next value (a bool flips);
    /// saved at once, a new sound is played.
    fn notify_step(&mut self, v: &mut NotifyView, row: NotifyRow, by: isize, fx: &mut Vec<Effect>) {
        let step = |len: usize, i: Option<usize>| -> usize {
            let len = isize::try_from(len).unwrap_or(1).max(1);
            let i = i.map_or(if by > 0 { -1 } else { 0 }, |i| {
                isize::try_from(i).unwrap_or(0)
            });
            usize::try_from((i + by).rem_euclid(len)).unwrap_or(0)
        };
        match row {
            NotifyRow::Sound | NotifyRow::InputSound => {
                let choices = self.notify_sound_choices(row);
                let cur = self.notify_sound(row);
                let next =
                    choices[step(choices.len(), choices.iter().position(|c| *c == cur))].clone();
                match row {
                    NotifyRow::InputSound => self.notify.input_sound = next.clone(),
                    _ => self.notify.sound = next.clone().unwrap_or_default(),
                }
                let label = Self::notify_sound_label(next.as_deref());
                v.notice = Some((format!("{}: {label}", row.label()), Level::Ok));
                // what it sounds like now: the new sound, or silence
                fx.push(match self.notify_row_sound(row) {
                    Some(spec) => Effect::PlaySound(spec),
                    None => Effect::StopSound,
                });
            }
            NotifyRow::Volume => {
                // louder/quieter up to the ends, never round: 100 % right
                // after 10 % would startle
                let vs = self.notify_volumes();
                let i = vs
                    .iter()
                    .position(|x| *x == self.notify.volume)
                    .unwrap_or(vs.len() - 1);
                self.notify.volume = vs[i.saturating_add_signed(by).min(vs.len() - 1)];
                let text = format!("{}: {}%", row.label(), self.notify.volume);
                // what it sounds like now
                v.notice = Some(match self.notify_row_sound(row) {
                    Some(spec) => {
                        fx.push(Effect::PlaySound(spec));
                        (text, Level::Ok)
                    }
                    None => (format!("{text} (no sound set)"), Level::Ok),
                });
            }
            NotifyRow::Timeout => {
                let t = self.notify_timeouts();
                let i = t.iter().position(|x| *x == self.notify.timeout_ms);
                self.notify.timeout_ms = t[step(t.len(), i)];
                v.notice = Some((
                    format!("{}: {}", row.label(), seconds(self.notify.timeout_ms)),
                    Level::Ok,
                ));
            }
            NotifyRow::Desktop => {
                self.notify.desktop = !self.notify.desktop;
                v.notice = Some((on_off(row.label(), self.notify.desktop), Level::Ok));
            }
            NotifyRow::WhenAttached => {
                self.notify.when_attached = !self.notify.when_attached;
                v.notice = Some((on_off(row.label(), self.notify.when_attached), Level::Ok));
            }
            NotifyRow::OnDone | NotifyRow::OnInput | NotifyRow::OnError => {
                let Some(e) = row.toggled_event() else {
                    return;
                };
                let on = !self.notify.events.contains(&e);
                self.notify.events.retain(|x| *x != e);
                if on {
                    self.notify.events.push(e);
                    self.notify.events.sort();
                }
                v.notice = Some((on_off(row.label(), on), Level::Ok));
            }
        }
        self.save_notify(row.key(), fx);
    }

    /// Enter on a sound row or the volume row: play what it is set to.
    fn notify_play(&mut self, v: &mut NotifyView, row: NotifyRow, fx: &mut Vec<Effect>) {
        match self.notify_row_sound(row) {
            Some(spec) => {
                v.notice = Some((format!("playing {spec}"), Level::Info));
                fx.push(Effect::PlaySound(spec));
            }
            None => {
                fx.push(Effect::StopSound);
                v.notice = Some(("no sound set: ←/→ picks one".into(), Level::Info));
            }
        }
    }

    /// The `[notify]` value of an entry as the screen has it (`None`:
    /// remove the entry).
    fn notify_value(&self, key: &str) -> Option<TableValue> {
        let n = &self.notify;
        match key {
            "sound" => Some(TableValue::Str(n.sound.clone())),
            "input_sound" => n.input_sound.clone().map(TableValue::Str),
            "volume" => Some(TableValue::Int(i64::from(n.volume))),
            "desktop" => Some(TableValue::Bool(n.desktop)),
            "timeout_ms" => Some(TableValue::Int(
                i64::try_from(n.timeout_ms).unwrap_or(i64::MAX),
            )),
            "events" => Some(TableValue::List(
                n.events.iter().map(|e| e.as_str().to_string()).collect(),
            )),
            "when_attached" => Some(TableValue::Bool(n.when_attached)),
            _ => None,
        }
    }

    /// Save `key` and every entry not saved yet.
    fn save_notify(&mut self, key: &'static str, fx: &mut Vec<Effect>) {
        if !self.notify_dirty.contains(&key) {
            self.notify_dirty.push(key);
        }
        let edits = self
            .notify_dirty
            .iter()
            .map(|k| ((*k).to_string(), self.notify_value(k)))
            .collect();
        fx.push(Effect::SaveNotify(edits));
        self.dirty = true;
    }

    fn on_notify_saved(&mut self, edits: &[TableEdit], result: Result<String, String>) {
        let (text, level) = match result {
            Ok(path) => {
                let saved: Vec<&'static str> = self
                    .notify_dirty
                    .iter()
                    .copied()
                    .filter(|k| {
                        edits
                            .iter()
                            .any(|(id, v)| id == k && *v == self.notify_value(k))
                    })
                    .collect();
                self.notify_dirty.retain(|k| !saved.contains(k));
                (format!("saved to {path}"), Level::Ok)
            }
            Err(e) => (format!("[notify] not saved: {e}"), Level::Error),
        };
        match &mut self.mode {
            Mode::Notify(v) => {
                v.notice = Some(match v.notice.take() {
                    Some((old, Level::Ok)) if level == Level::Ok => {
                        (format!("{old} · {text}"), level)
                    }
                    _ => (text, level),
                });
            }
            _ => self.flash(text, level),
        }
        self.dirty = true;
    }

    fn on_notify_tried(&mut self, what: &str, problems: Vec<String>) {
        if problems.is_empty() {
            return;
        }
        let text = format!("{what}: {}", problems.join("; "));
        match &mut self.mode {
            Mode::Notify(v) => v.notice = Some((text, Level::Error)),
            _ => self.flash(text, Level::Error),
        }
        self.dirty = true;
    }

    // ----- groups -------------------------------------------------------------

    /// Collapse or expand group `name` of machine `host`. This machine's
    /// groups keep their state in its database; another machine's are
    /// this machine's view, stored in this machine's `meta` table (under
    /// that machine's own key: never shared with a group of the same name
    /// here).
    fn set_collapsed(
        &mut self,
        host: &HostId,
        name: Option<String>,
        collapsed: bool,
        fx: &mut Vec<Effect>,
    ) {
        if self.filtering() {
            self.flash(
                "groups stay expanded while a filter is active".into(),
                Level::Info,
            );
            return;
        }
        let changed = self.world_mut(host).is_some_and(|w| {
            if collapsed {
                w.collapsed.insert(name.clone())
            } else {
                w.collapsed.remove(&name)
            }
        });
        self.rebuild(
            Some(RowKey::Group(host.clone(), name.clone())),
            Fallback::Clamp,
        );
        if changed && !host.is_local() {
            self.save_view(host, fx);
        }
        if changed && host.is_local() {
            if let Some(g) = name {
                let label = format!("save group {g}");
                self.run(
                    host,
                    Action::SetCollapsed {
                        group: g,
                        collapsed,
                    },
                    label,
                    None,
                    fx,
                );
            }
        }
    }

    /// Fold or unfold the row of machine `host` (this machine's in memory,
    /// another machine's stored in this machine's `meta` table; its worker
    /// polls slowly while folded).
    fn set_host_folded(&mut self, host: &HostId, folded: bool, fx: &mut Vec<Effect>) {
        if self.filtering() {
            self.flash(
                "machines stay expanded while a filter is active".into(),
                Level::Info,
            );
            return;
        }
        let changed = self.world_mut(host).is_some_and(|w| {
            let changed = w.folded != folded;
            w.folded = folded;
            changed
        });
        self.rebuild(Some(RowKey::Host(host.clone())), Fallback::Clamp);
        if changed {
            self.host_folded(host, folded, fx);
        }
    }

    fn collapse_selected(&mut self, fx: &mut Vec<Effect>) {
        match self.selected_row().cloned() {
            Some(Row::Group {
                host,
                name,
                collapsed: false,
                ..
            }) => self.set_collapsed(&host, name, true, fx),
            Some(Row::Host {
                host,
                collapsed: false,
                ..
            }) => self.set_host_folded(&host, true, fx),
            Some(row @ Row::Session { .. }) => {
                // Only groups with a header can collapse; without one the
                // session folds its machine's row (when there are such).
                let fold = self
                    .row_session(&row)
                    .and_then(|s| self.fold_of_session(row.host(), s));
                match fold {
                    Some(RowKey::Group(host, name)) => self.set_collapsed(&host, name, true, fx),
                    Some(RowKey::Host(host)) => self.set_host_folded(&host, true, fx),
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn expand_selected(&mut self, fx: &mut Vec<Effect>) {
        match self.selected_row().cloned() {
            Some(Row::Group {
                host,
                name,
                collapsed: true,
                ..
            }) => self.set_collapsed(&host, name, false, fx),
            Some(Row::Host {
                host,
                collapsed: true,
                ..
            }) => self.set_host_folded(&host, false, fx),
            _ => {}
        }
    }

    fn toggle_selected_group(&mut self, fx: &mut Vec<Effect>) {
        match self.selected_row().cloned() {
            Some(Row::Group {
                host,
                name,
                collapsed,
                ..
            }) => self.set_collapsed(&host, name, !collapsed, fx),
            Some(Row::Host {
                host, collapsed, ..
            }) => self.set_host_folded(&host, !collapsed, fx),
            _ => {}
        }
    }

    /// Select the next session that needs attention (on any machine),
    /// unfolding its machine and expanding its group if they are folded.
    fn jump_waiting(&mut self, fx: &mut Vec<Effect>) {
        let n = self.rows.len();
        for off in 1..=n {
            let i = (self.selected + off) % n;
            if self.row_live(&self.rows[i])
                && self
                    .row_session(&self.rows[i])
                    .is_some_and(|s| s.status == Status::Waiting)
            {
                self.move_to(i);
                return;
            }
        }
        match self.hidden_waiting() {
            Some((key, group)) => {
                if self.hosts_shown() && self.world(&key.host).is_some_and(|w| w.folded) {
                    self.set_host_folded(&key.host, false, fx);
                }
                self.set_collapsed(&key.host, group, false, fx);
                if let Some(i) = self.find(&RowKey::Session(key)) {
                    self.move_to(i);
                }
            }
            None => self.flash("no session is waiting".into(), Level::Info),
        }
    }

    // ----- enter / attach -----------------------------------------------------

    fn enter(&mut self, fx: &mut Vec<Effect>) {
        match self.selected_row().cloned() {
            Some(Row::Host { host, .. })
                if self
                    .world(&host)
                    .and_then(|w| w.link.as_ref())
                    .is_some_and(Link::needs_connect) =>
            {
                self.connect(&host, fx);
            }
            Some(Row::Group { .. } | Row::Host { .. }) => self.toggle_selected_group(fx),
            Some(row @ Row::Session { .. }) => {
                let Some(s) = self.row_session(&row) else {
                    return;
                };
                let key = SessionKey::new(row.host().clone(), s.id.clone());
                // By the pane, not the status word: an error reported while
                // the process still runs is attached to (to see what went
                // wrong); starting it would be refused (already running).
                match self.enter_action(&key.host, s) {
                    EnterAction::Attach => self.attach(key, fx),
                    EnterAction::StartAttach => {
                        let message = format!(
                            "'{}'{} is {}. Start it and attach?",
                            s.title,
                            on_machine(&key.host),
                            s.status
                        );
                        self.mode = Mode::Dialog(Dialog::Confirm(Confirm {
                            kind: ConfirmKind::StartAttach(key),
                            title: "Start session".into(),
                            message,
                            default_yes: true,
                        }));
                    }
                    EnterAction::Refused(why) => self.flash(why, Level::Info),
                }
            }
            None => {}
        }
    }

    // ----- dialogs ------------------------------------------------------------

    /// The new-session dialog; with `parent` (id, title) the new session is
    /// created as that session's child.
    fn open_new(&mut self, parent: Option<(String, String)>) {
        if self.refuse_if_not_live_selected() {
            return;
        }
        // On the machine of the selected row (a child: its parent's).
        let host = self.selected_host().cloned().unwrap_or_default();
        let (path, group) = self.new_defaults(&host);
        let tool = self.choices_for(&host).default_tool_index();
        let machine = if !self.hosts_shown() {
            MachineField::None
        } else if parent.is_some() {
            MachineField::Fixed
        } else {
            MachineField::Choice
        };
        self.mode = Mode::Dialog(Dialog::New(NewForm {
            host,
            path: TextInput::new(&path),
            title: TextInput::default(),
            group: TextInput::new(&group),
            tool,
            account: 0,
            start: true,
            focus: NewField::Title,
            error: None,
            busy: None,
            parent,
            machine,
            proposed: Box::new((path, group)),
        }));
    }

    /// The selected session if it can be forked; otherwise says why not.
    fn fork_source(&mut self) -> Option<(SessionKey, String, Option<String>)> {
        if self.refuse_if_not_live_selected() {
            return None;
        }
        let (Some(key), Some(s)) = (self.selected_session_key(), self.selected_session()) else {
            self.flash("select the session to fork".into(), Level::Info);
            return None;
        };
        if let Some(why) = s.fork_refusal() {
            self.flash(why, Level::Info);
            return None;
        }
        Some((key, s.title.clone(), s.group.clone()))
    }

    /// `f`: fork the selected session with the defaults and start the fork
    /// (in the background); the selection moves to it once it is listed.
    fn quick_fork(&mut self, fx: &mut Vec<Effect>) {
        let Some((key, title, _)) = self.fork_source() else {
            return;
        };
        let req = ForkRequest {
            source: key.id,
            title: None,
            group: None,
            start: true,
        };
        // (before the run: a request queued says so instead)
        self.flash(format!("forking {title}…"), Level::Info);
        self.run(
            &key.host,
            Action::Fork(req),
            format!("fork {title}"),
            None,
            fx,
        );
    }

    /// `F`: the fork dialog, its name and group prefilled.
    fn open_fork(&mut self) {
        let Some((key, title, group)) = self.fork_source() else {
            return;
        };
        let name = crate::core::manager::default_fork_title(&title);
        self.mode = Mode::Dialog(Dialog::Fork(ForkForm {
            host: key.host,
            source: (key.id, title),
            title: TextInput::new(&name),
            group: TextInput::new(group.as_deref().unwrap_or("")),
            start: true,
            focus: ForkField::Title,
            error: None,
            busy: None,
        }));
    }

    fn open_delete(&mut self) {
        if self.refuse_if_not_live_selected() {
            return;
        }
        if let Some(Row::Group {
            host, name, total, ..
        }) = self.selected_row()
        {
            let host = host.clone();
            let Some(name) = name.clone() else {
                self.flash("select a session or a group".into(), Level::Info);
                return;
            };
            let on = on_machine(&host);
            let message = if *total == 0 {
                format!("Delete the empty group '{name}'{on}?")
            } else {
                format!(
                    "Delete the group '{name}'{on}? Its {total} session(s) are kept and become \
                     ungrouped."
                )
            };
            self.mode = Mode::Dialog(Dialog::Confirm(Confirm {
                kind: ConfirmKind::DeleteGroup(host, name),
                title: "Delete group".into(),
                message,
                default_yes: true,
            }));
            return;
        }
        if let Some(Row::Host { .. }) = self.selected_row() {
            self.flash("select a session or a group".into(), Level::Info);
            return;
        }
        let (Some(key), Some(s)) = (self.selected_session_key(), self.selected_session()) else {
            self.flash("select a session first".into(), Level::Info);
            return;
        };
        // (the delete kills a live pane whatever the status says)
        let on = on_machine(&key.host);
        let message = if s.status.is_live() {
            format!(
                "Delete '{}'{on}? It is {}: its tmux session is killed and its data removed.",
                s.title, s.status
            )
        } else if self.pane_live(&key.host, s) {
            format!(
                "Delete '{}'{on}? It is {} but its pane is still live: its tmux session is \
                 killed and its data removed.",
                s.title, s.status
            )
        } else {
            format!("Delete '{}'{on}? Its data is removed.", s.title)
        };
        if self.refuse_if_busy(&key) {
            return;
        }
        self.mode = Mode::Dialog(Dialog::Confirm(Confirm {
            kind: ConfirmKind::Delete(key),
            title: "Delete session".into(),
            message,
            default_yes: true,
        }));
    }

    fn open_rename(&mut self) {
        // A machine's name is this machine's own business: no connection
        // is needed for it.
        if let Some(Row::Host { host, .. }) = self.selected_row() {
            let host = host.clone();
            let name = self.label(&host).to_string();
            self.mode = Mode::Dialog(Dialog::RenameMachine(Prompt {
                host,
                input: TextInput::new(&name),
                session_title: name.clone(),
                id: name,
                error: None,
                busy: None,
                completion: None,
            }));
            return;
        }
        if self.refuse_if_not_live_selected() {
            return;
        }
        if let Some(Row::Group { host, name, .. }) = self.selected_row() {
            let host = host.clone();
            let name = name.clone().unwrap_or_default();
            self.mode = Mode::Dialog(Dialog::RenameGroup(Prompt {
                host,
                input: TextInput::new(&name),
                session_title: if name.is_empty() {
                    "ungrouped".into()
                } else {
                    name.clone()
                },
                id: name,
                error: None,
                busy: None,
                completion: None,
            }));
            return;
        }
        let (Some(key), Some(s)) = (self.selected_session_key(), self.selected_session()) else {
            self.flash("select a session first".into(), Level::Info);
            return;
        };
        self.mode = Mode::Dialog(Dialog::Rename(Prompt {
            host: key.host,
            id: key.id,
            session_title: s.title.clone(),
            input: TextInput::new(&s.title),
            error: None,
            busy: None,
            completion: None,
        }));
    }

    fn open_move(&mut self) {
        if self.refuse_if_not_live_selected() {
            return;
        }
        let (Some(key), Some(s)) = (self.selected_session_key(), self.selected_session()) else {
            self.flash("select a session first".into(), Level::Info);
            return;
        };
        self.mode = Mode::Dialog(Dialog::Move(Prompt {
            host: key.host,
            id: key.id,
            session_title: s.title.clone(),
            input: TextInput::new(s.group.as_deref().unwrap_or("")),
            error: None,
            busy: None,
            completion: None,
        }));
    }

    fn key_dialog(&mut self, k: KeyEvent, d: Dialog, fx: &mut Vec<Effect>) {
        // While a request is in flight only Esc (close) is accepted.
        if d.busy().is_some() {
            if k.code != KeyCode::Esc {
                self.mode = Mode::Dialog(d);
            }
            return;
        }
        match d {
            Dialog::Confirm(c) => self.key_confirm(k, c, fx),
            Dialog::New(f) => self.key_new(k, f, fx),
            Dialog::Fork(f) => self.key_fork(k, f, fx),
            Dialog::Rename(p) => self.key_rename(k, p, fx),
            Dialog::Move(p) => self.key_move(k, p, fx),
            Dialog::RenameGroup(p) => self.key_rename_group(k, p, fx),
            Dialog::RenameMachine(p) => self.key_rename_machine(k, p, fx),
            Dialog::Groups(p) => self.key_picker(k, p, fx),
        }
    }

    fn key_confirm(&mut self, k: KeyEvent, c: Confirm, fx: &mut Vec<Effect>) {
        let yes = match k.code {
            KeyCode::Char('y' | 'Y') => true,
            KeyCode::Enter => c.default_yes,
            KeyCode::Char('n' | 'N' | 'q') | KeyCode::Esc => false,
            _ => {
                self.mode = Mode::Dialog(Dialog::Confirm(c));
                return;
            }
        };
        if !yes {
            return;
        }
        // Its machine may have gone (not live) since the dialog opened.
        let host = match &c.kind {
            ConfirmKind::Delete(k) | ConfirmKind::StartAttach(k) => Some(&k.host),
            ConfirmKind::DeleteGroup(h, _) => Some(h),
            ConfirmKind::Recover(_) | ConfirmKind::Disconnect(_) => None,
        };
        if let Some(h) = host.cloned() {
            if self.refuse_if_not_live(&h) {
                return;
            }
        }
        // The busy guard already ran when these dialogs opened; checked
        // again so that no path around it can queue a second action.
        if let ConfirmKind::Delete(key) | ConfirmKind::StartAttach(key) = &c.kind {
            if self.refuse_if_busy(key) {
                return;
            }
        }
        match c.kind {
            ConfirmKind::Delete(key) => {
                let label = format!("delete {}", self.title_of(&key));
                self.run(
                    &key.host,
                    Action::Delete(key.id.clone()),
                    label,
                    Some((&key.id, "deleting")),
                    fx,
                );
            }
            ConfirmKind::DeleteGroup(host, name) => {
                // The collapsed state goes once the delete succeeded.
                let label = format!("delete group {name}");
                self.run(&host, Action::DeleteGroup(name), label, None, fx);
            }
            ConfirmKind::StartAttach(key) => {
                let label = format!("start {}", self.title_of(&key));
                self.run(
                    &key.host,
                    Action::StartThenAttach(key.id.clone()),
                    label,
                    Some((&key.id, "starting")),
                    fx,
                );
            }
            ConfirmKind::Recover(counts) => self.recover_everywhere(counts, fx),
            ConfirmKind::Disconnect(host) => self.disconnect(&host, fx),
        }
    }

    fn key_rename(&mut self, k: KeyEvent, mut p: Prompt, fx: &mut Vec<Effect>) {
        match k.code {
            KeyCode::Esc => return,
            KeyCode::Enter => {
                let title = p.input.value().trim().to_string();
                if let Some(e) = self.not_live(&p.host) {
                    p.error = Some(e);
                } else if title.is_empty() {
                    p.error = Some("the title must not be empty".into());
                } else if title == p.session_title {
                    return; // unchanged: just close
                } else {
                    let label = format!("rename {}", p.session_title);
                    let req = self.run(
                        &p.host,
                        Action::Rename {
                            id: p.id.clone(),
                            title,
                        },
                        label,
                        None,
                        fx,
                    );
                    p.busy = Some(req);
                    p.error = None;
                }
            }
            _ => {
                if p.input.handle(k) {
                    p.error = None;
                }
            }
        }
        self.mode = Mode::Dialog(Dialog::Rename(p));
    }

    /// Why machine `host` cannot be called `to` (`None`: it can): the
    /// name's form, and no two machines of the list with one name.
    fn machine_name_refused(&self, host: &HostId, to: &str) -> Option<String> {
        use crate::core::config::{host_name_problem, machine_name_problem};
        let form = if host.is_local() {
            machine_name_problem(to)
        } else {
            host_name_problem(to)
        };
        if form.is_some() {
            return form;
        }
        self.worlds()
            .filter(|w| w.host != *host)
            .any(|w| self.label(&w.host).eq_ignore_ascii_case(to))
            .then(|| format!("there is already a machine named '{to}'"))
    }

    fn key_rename_machine(&mut self, k: KeyEvent, mut p: Prompt, fx: &mut Vec<Effect>) {
        match k.code {
            KeyCode::Esc => return,
            KeyCode::Enter => {
                let to = p.input.value().trim().to_string();
                if to == p.id {
                    return; // unchanged: just close
                }
                if let Some(e) = self.machine_name_refused(&p.host, &to) {
                    p.error = Some(e);
                } else if !self.actions.is_empty() {
                    // (the TUI starts over for it: an answer would be lost)
                    p.error = Some("an action is still running: try again when it is done".into());
                } else {
                    self.quit_saves(fx);
                    fx.push(Effect::RenameMachine { host: p.host, to });
                    return;
                }
            }
            _ => {
                if p.input.handle(k) {
                    p.error = None;
                }
            }
        }
        self.mode = Mode::Dialog(Dialog::RenameMachine(p));
    }

    fn key_rename_group(&mut self, k: KeyEvent, mut p: Prompt, fx: &mut Vec<Effect>) {
        match k.code {
            KeyCode::Esc => return,
            KeyCode::Enter => {
                let to = p.input.value().trim().to_string();
                if let Some(e) = self.not_live(&p.host) {
                    p.error = Some(e);
                } else if to.is_empty() {
                    p.error = Some("the group name must not be empty".into());
                } else if to == p.id {
                    return; // unchanged: just close
                } else {
                    let from = Some(p.id.clone()).filter(|f| !f.is_empty());
                    let label = match &from {
                        Some(f) => format!("rename group {f}"),
                        None => "group the ungrouped sessions".into(),
                    };
                    let req = self.run(&p.host, Action::RenameGroup { from, to }, label, None, fx);
                    p.busy = Some(req);
                    p.error = None;
                }
            }
            _ => {
                if p.input.handle(k) {
                    p.error = None;
                }
            }
        }
        self.mode = Mode::Dialog(Dialog::RenameGroup(p));
    }

    /// A group rename succeeded: the TUI's copy of the groups and
    /// sessions, and what it keeps by group name (collapsed, `-g` scope,
    /// the selection), follow at once rather than with the next status pass.
    /// `from: None`: the ungrouped sessions went into the new group `to`
    /// (listed last, as the next pass lists it; it starts expanded).
    fn group_renamed(
        &mut self,
        host: &HostId,
        from: Option<String>,
        to: String,
        fx: &mut Vec<Effect>,
    ) {
        let key = match self.selected_key() {
            Some(RowKey::Group(h, g)) if h == *host && g == from => {
                Some(RowKey::Group(h, Some(to.clone())))
            }
            k => k,
        };
        let show_archived = self.show_archived;
        let Some(w) = self.world_mut(host) else {
            return;
        };
        let mut refolded = false;
        for s in &mut w.all_sessions {
            if s.group == from {
                s.group = Some(to.clone());
            }
        }
        w.refilter(show_archived);
        if let Some(from) = from {
            if w.groups.iter().any(|g| g.name == to) {
                w.groups.retain(|g| g.name != from);
            } else if let Some(g) = w.groups.iter_mut().find(|g| g.name == from) {
                g.name = to.clone();
            }
            if w.known_groups.remove(&from) {
                w.known_groups.insert(to.clone());
            }
            if w.collapsed.remove(&Some(from.clone())) {
                w.collapsed.insert(Some(to.clone()));
                refolded = true;
            }
            // (`-g` is a view of this machine only)
            if host.is_local() && self.settings.scope_group.as_deref() == Some(from.as_str()) {
                self.settings.scope_group = Some(to);
            }
        }
        if refolded {
            // (another machine's fold state is stored by name; this
            // machine's flag is in its groups table and follows the rename)
            self.save_view(host, fx);
        }
        self.rebuild(key, Fallback::Clamp);
    }

    /// The group names of machine `host` (for completion).
    fn group_names(&self, host: &HostId) -> Vec<String> {
        let Some(w) = self.world(host) else {
            return Vec::new();
        };
        let mut names: Vec<String> = w.groups.iter().map(|g| g.name.clone()).collect();
        for s in &w.sessions {
            if let Some(g) = &s.group {
                if !names.contains(g) {
                    names.push(g.clone());
                }
            }
        }
        names.sort();
        names
    }

    fn key_move(&mut self, k: KeyEvent, mut p: Prompt, fx: &mut Vec<Effect>) {
        match k.code {
            KeyCode::Esc => return,
            KeyCode::Enter if self.not_live(&p.host).is_some() => {
                p.error = self.not_live(&p.host);
            }
            KeyCode::Enter => {
                let g = p.input.value().trim().to_string();
                let group = (!g.is_empty()).then_some(g);
                let label = format!("move {}", p.session_title);
                let req = self.run(
                    &p.host,
                    Action::Move {
                        id: p.id.clone(),
                        group,
                    },
                    label,
                    None,
                    fx,
                );
                p.busy = Some(req);
                p.error = None;
            }
            KeyCode::Tab | KeyCode::BackTab => {
                let (prefix, current) = match &p.completion {
                    Some((pre, i)) => (pre.clone(), Some(*i)),
                    None => (p.input.value().trim().to_string(), None),
                };
                let all = self.group_names(&p.host);
                let lower = prefix.to_lowercase();
                let matching: Vec<String> = all
                    .iter()
                    .filter(|n| n.to_lowercase().starts_with(&lower))
                    .cloned()
                    .collect();
                let names = if matching.is_empty() { all } else { matching };
                if !names.is_empty() {
                    let n = names.len();
                    let back = k.code == KeyCode::BackTab;
                    let next = match (current, back) {
                        (None, true) => n - 1,
                        (None, false) => 0,
                        (Some(i), true) => (i + n - 1) % n,
                        (Some(i), false) => (i + 1) % n,
                    };
                    p.completion = Some((prefix, next));
                    p.input.set(&names[next]);
                }
            }
            _ => {
                if p.input.handle(k) {
                    p.error = None;
                    p.completion = None;
                }
            }
        }
        self.mode = Mode::Dialog(Dialog::Move(p));
    }

    fn key_new(&mut self, k: KeyEvent, mut f: NewForm, fx: &mut Vec<Effect>) {
        // The tools and accounts of the machine chosen.
        let machine = self.choices_for(&f.host);
        let choices = |field: NewField, c: &Choices| match field {
            NewField::Tool => c.tools.len(),
            NewField::Account => c.accounts.len() + 1,
            _ => 2,
        };
        match k.code {
            KeyCode::Esc => return,
            KeyCode::Enter => {
                let path = f.path.value().trim().to_string();
                if let Some(e) = self.not_live(&f.host) {
                    f.error = Some(e);
                } else if path.is_empty() {
                    f.error = Some("the path is required".into());
                } else {
                    let opt = |t: &TextInput| {
                        let v = t.value().trim();
                        (!v.is_empty()).then(|| v.to_string())
                    };
                    let req = AddRequest {
                        path,
                        title: opt(&f.title),
                        group: opt(&f.group),
                        tool: machine
                            .tools
                            .get(f.tool)
                            .cloned()
                            .unwrap_or_else(|| machine.default_tool.clone()),
                        account: f
                            .account
                            .checked_sub(1)
                            .and_then(|i| machine.accounts.get(i).cloned()),
                        start: f.start,
                        parent: f.parent.as_ref().map(|(id, _)| id.clone()),
                    };
                    let label = "create session".to_string();
                    let id = self.run(&f.host, Action::Add(req), label, None, fx);
                    f.busy = Some(id);
                    f.error = None;
                }
            }
            KeyCode::Tab | KeyCode::Down => f.focus = f.step_focus(1),
            KeyCode::BackTab | KeyCode::Up => f.focus = f.step_focus(-1),
            code => match f.focus {
                NewField::Machine => {
                    let step = match code {
                        KeyCode::Right | KeyCode::Char(' ' | 'l') => 1,
                        KeyCode::Left | KeyCode::Char('h') => -1,
                        _ => 0,
                    };
                    if step != 0 {
                        self.step_machine(&mut f, step);
                    }
                }
                NewField::Path | NewField::Title | NewField::Group => {
                    let input = match f.focus {
                        NewField::Path => &mut f.path,
                        NewField::Title => &mut f.title,
                        _ => &mut f.group,
                    };
                    if input.handle(k) {
                        f.error = None;
                    }
                }
                field @ (NewField::Tool | NewField::Account | NewField::Start) => {
                    let n = choices(field, &machine).max(1);
                    let step = match code {
                        KeyCode::Right | KeyCode::Char(' ' | 'l') => 1,
                        KeyCode::Left | KeyCode::Char('h') => n - 1,
                        _ => 0,
                    };
                    match field {
                        NewField::Tool => f.tool = (f.tool + step) % n,
                        NewField::Account => f.account = (f.account + step) % n,
                        _ => {
                            if step != 0 {
                                f.start = !f.start;
                            }
                        }
                    }
                }
            },
        }
        self.mode = Mode::Dialog(Dialog::New(f));
    }

    fn key_fork(&mut self, k: KeyEvent, mut f: ForkForm, fx: &mut Vec<Effect>) {
        match k.code {
            KeyCode::Esc => return,
            KeyCode::Enter if self.not_live(&f.host).is_some() => {
                f.error = self.not_live(&f.host);
            }
            KeyCode::Enter => {
                // The prefilled (or an empty) name is the default: the core
                // makes it unique in the group. A name typed is the user's:
                // refused when the group already has it.
                let t = f.title.value().trim();
                let default = crate::core::manager::default_fork_title(&f.source.1);
                let title = (!t.is_empty() && t != default).then(|| t.to_string());
                let g = f.group.value().trim();
                let req = ForkRequest {
                    source: f.source.0.clone(),
                    title,
                    group: Some((!g.is_empty()).then(|| g.to_string())),
                    start: f.start,
                };
                let label = format!("fork {}", f.source.1);
                f.busy = Some(self.run(&f.host, Action::Fork(req), label, None, fx));
                f.error = None;
            }
            KeyCode::Tab | KeyCode::Down => f.focus = f.focus.step(1),
            KeyCode::BackTab | KeyCode::Up => f.focus = f.focus.step(ForkField::ALL.len() - 1),
            code => match f.focus {
                ForkField::Title | ForkField::Group => {
                    let input = if f.focus == ForkField::Title {
                        &mut f.title
                    } else {
                        &mut f.group
                    };
                    if input.handle(k) {
                        f.error = None;
                    }
                }
                ForkField::Start => {
                    if matches!(
                        code,
                        KeyCode::Right | KeyCode::Left | KeyCode::Char(' ' | 'l' | 'h')
                    ) {
                        f.start = !f.start;
                    }
                }
            },
        }
        self.mode = Mode::Dialog(Dialog::Fork(f));
    }
}

/// `app.sessions`, `app.groups`, `app.pending`, ... are this machine's,
/// as they were before there were other machines: the [`App`] derefs to
/// its local [`World`]. Code that deals with every machine uses
/// [`App::worlds`] and [`App::world`].
impl Deref for App {
    type Target = World;

    fn deref(&self) -> &World {
        &self.local
    }
}

impl DerefMut for App {
    fn deref_mut(&mut self) -> &mut World {
        &mut self.local
    }
}

#[cfg(test)]
mod tests;
