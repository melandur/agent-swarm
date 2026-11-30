//! Pure TUI state and the reducer: `update(msg) -> Vec<Effect>`.
//!
//! Nothing here performs IO. The runtime feeds in [`Msg`]s (keys, status
//! passes, preview captures, action results, timer ticks) and executes the
//! returned [`Effect`]s (start a session on the action worker, capture a
//! pane on the preview worker, attach, quit). Time is injected via [`Now`]
//! so every timer is testable.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::text::Line;

use crate::core::config::{Config, KeyEdit, NotifyConfig, TableEdit, TableValue};
use crate::core::death::DeathRecord;
use crate::core::model::{Group, Session, Status};
use crate::core::notify::NotifyEvent;
use crate::core::recover::RecoverSummary;
use crate::core::tmux::{PaneInfo, TmuxSnapshot};
use crate::tui::input::TextInput;
use crate::tui::keys::{self, Cmd, Key, Keymap, Scope, ScreenCmd};
use crate::tui::layout;
use crate::tui::rows::{self, Row, RowKey};
use crate::tui::theme::{self, Theme};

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
            no_color: crate::core::util::no_color(),
            theme: theme.theme,
            notify: config.notify.clone(),
            sounds: Vec::new(),
        }
    }

    fn in_scope(&self, s: &Session) -> bool {
        self.scope_group
            .as_ref()
            .is_none_or(|g| s.group.as_ref() == Some(g))
    }
}

// ----- messages and effects ------------------------------------------------

/// Result of one status pass, as sent by the status worker.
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionRequest {
    pub req: u64,
    pub action: Action,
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionOutcome {
    pub req: u64,
    pub result: Result<ActionOk, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureRequest {
    pub id: String,
    pub tmux_session: String,
    pub lines: usize,
    pub activity: i64,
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
    /// A worker thread panicked or stopped.
    WorkerDied(String),
    /// A timer deadline passed (see [`App::next_deadline`]).
    Tick,
    /// SIGTERM, SIGHUP or SIGINT arrived: quit (restoring the terminal).
    Signal(i32),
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
    /// What an [`Effect::PlaySound`] or [`Effect::TestNotify`] could not
    /// do (empty: everything started).
    NotifyTried {
        what: String,
        problems: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    Quit,
    /// Leave the TUI, attach to the session, come back.
    Attach(String),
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
    Delete(String),
    DeleteGroup(String),
    StartAttach(String),
    /// Restart this many sessions (recover).
    Recover(usize),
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
    Title,
    Path,
    Group,
    Tool,
    Account,
    Start,
}

impl NewField {
    /// In display order (the order Tab moves through).
    pub const ALL: [NewField; 6] = [
        NewField::Title,
        NewField::Path,
        NewField::Group,
        NewField::Tool,
        NewField::Account,
        NewField::Start,
    ];

    fn pos(self) -> usize {
        NewField::ALL.iter().position(|f| *f == self).unwrap_or(0)
    }

    fn next(self) -> NewField {
        NewField::ALL[(self.pos() + 1) % NewField::ALL.len()]
    }

    fn prev(self) -> NewField {
        NewField::ALL[(self.pos() + NewField::ALL.len() - 1) % NewField::ALL.len()]
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewForm {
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
}

impl Dialog {
    fn busy(&self) -> Option<u64> {
        match self {
            Dialog::Confirm(_) => None,
            Dialog::New(f) => f.busy,
            Dialog::Fork(f) => f.busy,
            Dialog::Rename(p) | Dialog::Move(p) | Dialog::RenameGroup(p) => p.busy,
        }
    }

    fn fail(&mut self, e: String) {
        match self {
            Dialog::Confirm(_) => {}
            Dialog::New(f) => {
                f.busy = None;
                f.error = Some(e);
            }
            Dialog::Fork(f) => {
                f.busy = None;
                f.error = Some(e);
            }
            Dialog::Rename(p) | Dialog::Move(p) | Dialog::RenameGroup(p) => {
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
    label: String,
    session: Option<String>,
    quiet: bool,
    /// The group a `DeleteGroup` removes: its collapsed state is dropped
    /// once the delete succeeded (never before: a failed delete leaves the
    /// group as it was).
    deleted_group: Option<String>,
    /// The (old, new) names of a `RenameGroup`: its collapsed state, the
    /// `-g` scope and the selection move to the new name once it succeeded.
    renamed_group: Option<(Option<String>, String)>,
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
    /// Session the preview shows (the selected one).
    pub target: Option<String>,
    /// When to capture (or check whether to capture) next.
    pub due: Option<Instant>,
    pub in_flight: Option<(String, Instant)>,
    pub cache: HashMap<String, PreviewEntry>,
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
    /// The sessions the list can show, in database order (group, creation
    /// time): non-archived ones, plus archived ones while `show_archived`.
    pub sessions: Vec<Session>,
    /// Every session of the last status pass (within the group scope).
    pub all_sessions: Vec<Session>,
    /// Archived sessions are listed too (toggle `A`).
    pub show_archived: bool,
    /// Newest death record per session.
    pub deaths: HashMap<String, DeathRecord>,
    /// What `recover` would restart (banner, key `v`).
    pub recover: RecoverSummary,
    /// The signal that ended the TUI, if one did.
    pub exit_signal: Option<i32>,
    pub groups: Vec<Group>,
    pub snapshot: Option<TmuxSnapshot>,
    pub tmux_error: Option<String>,
    pub pass_error: Option<String>,
    pub pass_ms: Option<f64>,
    /// A first status pass arrived.
    pub loaded: bool,
    /// Collapsed groups (`None` = the ungrouped pseudo-group).
    pub collapsed: HashSet<Option<String>>,
    known_groups: HashSet<String>,
    pub filter: String,
    pub status_filter: Option<Status>,
    pub rows: Vec<Row>,
    pub selected: usize,
    pub scroll: usize,
    pub mode: Mode,
    pub flash: Option<Flash>,
    /// Session id → action in progress ("stopping", ...).
    pub pending: HashMap<String, String>,
    actions: HashMap<u64, InFlight>,
    select_on_appear: Option<String>,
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
}

impl App {
    pub fn new(settings: Settings, size: (u16, u16), now: Now) -> App {
        let settings_notify = settings.notify.clone();
        App {
            settings,
            sessions: Vec::new(),
            all_sessions: Vec::new(),
            show_archived: false,
            deaths: HashMap::new(),
            recover: RecoverSummary::default(),
            exit_signal: None,
            groups: Vec::new(),
            snapshot: None,
            tmux_error: None,
            pass_error: None,
            pass_ms: None,
            loaded: false,
            collapsed: HashSet::new(),
            known_groups: HashSet::new(),
            filter: String::new(),
            status_filter: None,
            rows: Vec::new(),
            selected: 0,
            scroll: 0,
            mode: Mode::Normal,
            flash: None,
            pending: HashMap::new(),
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

    pub fn session(&self, id: &str) -> Option<&Session> {
        self.sessions.iter().find(|s| s.id == id)
    }

    /// How the session's current (last) launch ended, if it did.
    pub fn last_death(&self, s: &Session) -> Option<&DeathRecord> {
        self.deaths
            .get(&s.id)
            .filter(|d| d.launch_gen == s.launch_gen && !s.status.is_live())
    }

    /// Non-archived sessions in scope (what counts and summaries show).
    pub fn active_sessions(&self) -> impl Iterator<Item = &Session> {
        self.sessions.iter().filter(|s| s.archived_at.is_none())
    }

    /// Rebuild `sessions` from `all_sessions` for the archived toggle.
    fn refilter(&mut self) {
        let show = self.show_archived;
        self.sessions = self
            .all_sessions
            .iter()
            .filter(|s| show || s.archived_at.is_none())
            .cloned()
            .collect();
    }

    pub fn selected_row(&self) -> Option<&Row> {
        self.rows.get(self.selected)
    }

    pub fn selected_session(&self) -> Option<&Session> {
        match self.rows.get(self.selected)? {
            Row::Session { index, .. } => self.sessions.get(*index),
            Row::Group { .. } => None,
        }
    }

    fn selected_key(&self) -> Option<RowKey> {
        self.rows.get(self.selected)?.key(&self.sessions)
    }

    fn find(&self, key: &RowKey) -> Option<usize> {
        self.rows
            .iter()
            .position(|r| r.key(&self.sessions).as_ref() == Some(key))
    }

    pub fn pane(&self, s: &Session) -> Option<&PaneInfo> {
        self.snapshot.as_ref()?.get(&s.tmux_session)
    }

    /// Whether the session's tmux session has a live pane (as of the last
    /// status pass): the core's own predicate
    /// ([`crate::core::TmuxSnapshot::pane_live`]), not the status word.
    /// Attach needs one, start refuses one; `session show` says "running"
    /// by the same fact.
    pub fn pane_live(&self, s: &Session) -> bool {
        self.snapshot
            .as_ref()
            .is_some_and(|sn| sn.pane_live(&s.tmux_session))
    }

    /// Something runs, or is meant to run: a live pane, or a live status
    /// (a launch whose end the core has not recorded, e.g. one still
    /// creating its tmux session). What stop and restart act on, what
    /// start refuses and what `recover` leaves alone.
    pub fn running(&self, s: &Session) -> bool {
        s.status.is_live() || self.pane_live(s)
    }

    /// Starting `s` is taken by the reducer (no action in flight on it)
    /// and not refused by the core (nothing running, not archived).
    fn startable(&self, s: &Session) -> bool {
        !self.running(s) && s.archived_at.is_none() && !self.pending.contains_key(&s.id)
    }

    /// Why an action on session `id` is not taken now: one is in flight.
    fn busy_message(&self, id: &str) -> Option<String> {
        let p = self.pending.get(id)?;
        Some(format!("{} is busy ({p}…)", self.title_of(id)))
    }

    /// What Enter does on session `s`.
    pub fn enter_action(&self, s: &Session) -> EnterAction {
        if self.pane_live(s) {
            return EnterAction::Attach;
        }
        if self.startable(s) {
            return EnterAction::StartAttach;
        }
        EnterAction::Refused(if let Some(busy) = self.busy_message(&s.id) {
            busy
        } else if s.archived_at.is_some() {
            format!(
                "{} is archived: unarchive it to start it (agent-swarm session unarchive {})",
                s.title,
                s.short_id()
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
    pub fn activity_ms(&self, s: &Session) -> i64 {
        let pane = self
            .pane(s)
            .filter(|p| !p.dead && p.activity > 0)
            .map_or(0, |p| p.activity * 1000);
        pane.max(s.last_activity_at.unwrap_or(0))
            .max(s.status_updated_at)
    }

    /// When the next shown age label ("5s", "3m", ...) changes its text.
    fn next_age_change(&self) -> Option<i64> {
        let now = self.now.wall_ms;
        // Saturating: stored times come from other programs too (an
        // imported "last activity" far in the future must not overflow).
        let next = |t: i64| -> i64 {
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
        };
        let selected = self.selected_session().map(|s| next(s.status_updated_at));
        self.sessions
            .iter()
            .map(|s| next(self.activity_ms(s)))
            .chain(selected)
            .min()
    }

    pub fn filtering(&self) -> bool {
        !self.filter.trim().is_empty() || self.status_filter.is_some()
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
        let s = self.selected_session();
        let busy = s.is_some_and(|s| self.pending.contains_key(&s.id));
        // Something to stop: a live status, or a live pane (start refuses
        // a live pane whatever the status says).
        let running = s.is_some_and(|s| self.running(s));
        let archived = s.is_some_and(|s| s.archived_at.is_some());
        let startable = s.is_some_and(|s| self.startable(s));
        let group = match row {
            Some(Row::Group {
                name, collapsed, ..
            }) => Some((name, *collapsed)),
            _ => None,
        };
        let folds = !self.filtering();
        match cmd {
            Cmd::Attach => match row {
                Some(Row::Group { .. }) => folds,
                // a live pane: attach; otherwise start first (asks)
                Some(Row::Session { .. }) => {
                    s.is_some_and(|s| !matches!(self.enter_action(s), EnterAction::Refused(_)))
                }
                None => false,
            },
            Cmd::ToggleGroup => folds && group.is_some(),
            Cmd::Expand => folds && group.is_some_and(|(_, c)| c),
            Cmd::Collapse => {
                folds
                    && match (group, s) {
                        (Some((_, collapsed)), _) => !collapsed,
                        // a session folds its group (one with a header)
                        (None, Some(s)) => self.find(&RowKey::Group(s.group.clone())).is_some(),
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
            Cmd::Delete => match group {
                Some((name, _)) => name.is_some(),
                None => s.is_some() && !busy,
            },
            Cmd::NewChild | Cmd::Move => s.is_some(),
            // (on the ungrouped header: put them all into a new group)
            Cmd::Rename => group.is_some() || s.is_some(),
            // (forking only reads the source: running or busy is fine)
            Cmd::Fork | Cmd::ForkOptions => s.is_some_and(|s| s.fork_refusal().is_none()),
            Cmd::NextWaiting => {
                let listed = self.rows.iter().any(|r| match r {
                    Row::Session { index, .. } => self
                        .sessions
                        .get(*index)
                        .is_some_and(|s| s.status == Status::Waiting),
                    Row::Group { .. } => false,
                });
                // (a hidden one is found by expanding its group, which a
                // filter does not allow)
                listed
                    || (!self.filtering()
                        && self.sessions.iter().any(|s| {
                            s.status == Status::Waiting && self.collapsed.contains(&s.group)
                        }))
            }
            Cmd::Recover => self.recover.count > 0,
            Cmd::ClearFilters => self.filtering(),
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
            | Cmd::FilterClear => true,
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
        take(
            self.preview
                .due
                .filter(|_| self.preview.in_flight.is_none()),
        );
        take(self.age_due.map(|due| {
            let wait = u64::try_from(due - self.now.wall_ms).unwrap_or(0);
            self.now.mono + Duration::from_millis(wait)
        }));
        take(
            self.preview
                .in_flight
                .as_ref()
                .map(|(_, since)| *since + PREVIEW_IN_FLIGHT_TIMEOUT),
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
            Msg::Status(u) => self.on_status(*u),
            Msg::Preview(p) => self.on_preview(*p),
            Msg::ActionDone(o) => self.on_action_done(o, &mut fx),
            Msg::AttachDone { id, result } => {
                if let Err(e) = result {
                    let title = self.title_of(&id);
                    self.flash(format!("attach {title} failed: {e}"), Level::Error);
                }
                // The pane has surely changed while we were away.
                self.preview.cache.remove(&id);
                if self.preview.target.as_deref() == Some(id.as_str()) {
                    self.preview.due = Some(now.mono);
                }
                self.dirty = true;
                fx.push(Effect::RefreshStatus);
            }
            Msg::WorkerDied(name) => {
                let text =
                    format!("internal error: the {name} worker stopped; restart agent-swarm");
                self.fatal = Some(text.clone());
                self.flash(text, Level::Error);
            }
            Msg::Tick => {}
            Msg::Signal(sig) => {
                self.exit_signal = Some(sig);
                fx.push(Effect::Quit);
            }
            Msg::Progress(text) => self.flash(text, Level::Info),
            Msg::KeysSaved { edits, result } => self.on_keys_saved(&edits, result),
            Msg::NotifySaved { edits, result } => self.on_notify_saved(&edits, result),
            Msg::NotifyTried { what, problems } => self.on_notify_tried(&what, problems),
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

    fn title_of(&self, id: &str) -> String {
        self.session(id)
            .map(|s| s.title.clone())
            .unwrap_or_else(|| crate::core::util::short_id(id).to_string())
    }

    // ----- rows and selection ---------------------------------------------

    fn rebuild(&mut self, key: Option<RowKey>, fallback: Fallback) {
        let old = self.selected;
        self.rows = rows::build(
            &self.sessions,
            &self.groups,
            rows::View {
                collapsed: &self.collapsed,
                filter: &self.filter,
                status: self.status_filter,
                archived: self.show_archived,
            },
        );
        let last = self.rows.len().saturating_sub(1);
        let appeared = self
            .select_on_appear
            .clone()
            .and_then(|id| self.find(&RowKey::Session(id)));
        if let Some(i) = appeared {
            self.select_on_appear = None;
            self.selected = i;
        } else if let Some(i) = key.as_ref().and_then(|k| self.find(k)) {
            self.selected = i;
        } else {
            self.selected = match fallback {
                Fallback::Clamp => old.min(last),
                Fallback::FirstSession => self.first_session_row().unwrap_or(0),
            };
        }
        self.ensure_visible();
        self.dirty = true;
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
        if self.selected < self.scroll {
            self.scroll = self.selected;
        } else if self.selected >= self.scroll + h {
            self.scroll = self.selected + 1 - h;
        }
        self.scroll = self.scroll.min(len.saturating_sub(h));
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

    fn on_status(&mut self, u: StatusUpdate) {
        let key = self.selected_key();
        let first = !self.loaded;
        self.loaded = true;
        // The pass time alone does not force a redraw: it is shown with the
        // next frame drawn for any other reason.
        self.pass_ms = Some(u.elapsed.as_secs_f64() * 1000.0);
        let snapshot_changed = u.snapshot.as_ref().is_some_and(|n| {
            self.snapshot
                .as_ref()
                .is_none_or(|o| o.server_running != n.server_running || o.sessions != n.sessions)
        });
        let scope = self.settings.scope_group.clone();
        let sessions: Option<Vec<Session>> = u.sessions.map(|v| {
            v.into_iter()
                .filter(|s| self.settings.in_scope(s))
                .collect()
        });
        let groups: Option<Vec<Group>> = u.groups.map(|g| {
            g.into_iter()
                .filter(|g| scope.as_ref().is_none_or(|s| *s == g.name))
                .collect()
        });
        let changed = first
            || u.error != self.pass_error
            || u.tmux_error != self.tmux_error
            || snapshot_changed
            || groups.as_ref().is_some_and(|g| *g != self.groups)
            || sessions
                .as_ref()
                .is_some_and(|new| *new != self.all_sessions)
            || u.deaths.as_ref().is_some_and(|d| *d != self.deaths)
            || u.recover.is_some_and(|r| r != self.recover);
        if !changed {
            return;
        }
        self.pass_error = u.error;
        self.tmux_error = u.tmux_error;
        if let Some(d) = u.deaths {
            self.deaths = d;
        }
        if let Some(r) = u.recover {
            self.recover = r;
        }
        if let Some(groups) = groups {
            for g in &groups {
                if self.known_groups.insert(g.name.clone()) && g.collapsed {
                    self.collapsed.insert(Some(g.name.clone()));
                }
            }
            self.groups = groups;
        }
        if let Some(sessions) = sessions {
            self.all_sessions = sessions;
            self.refilter();
            let ids: HashSet<&str> = self.sessions.iter().map(|s| s.id.as_str()).collect();
            self.preview.cache.retain(|id, _| ids.contains(id.as_str()));
        }
        if u.snapshot.is_some() {
            self.snapshot = u.snapshot;
        }
        if first {
            self.rebuild(None, Fallback::FirstSession);
        } else {
            self.rebuild(key, Fallback::Clamp);
        }
        // New pane activity for the previewed session: capture soon.
        if self.preview.due.is_none() && self.preview.in_flight.is_none() {
            if let Some(id) = self.preview.target.clone() {
                if self.preview_needs_capture(&id) {
                    self.preview.due = Some(self.now.mono);
                }
            }
        }
    }

    // ----- preview ----------------------------------------------------------

    /// Whether the cached capture of `id` may be out of date.
    fn preview_needs_capture(&self, id: &str) -> bool {
        let Some(s) = self.session(id) else {
            return false;
        };
        let Some(lines) = self.preview_lines() else {
            return false;
        };
        let pane = self.pane(s);
        if pane.is_none() && !s.status.is_live() {
            // Ended: nothing to capture, but the lines recorded when it
            // ended can be shown (fetched once per death).
            return self.last_death(s).is_some_and(|d| {
                self.preview
                    .cache
                    .get(id)
                    .is_none_or(|e| !e.recorded || e.captured_at_ms < d.detected_at)
            });
        }
        let activity = pane.map_or(0, |p| p.activity);
        // The activity stamp comes from the last status pass, so it lags by
        // up to one interval: a pane active in the last few seconds is
        // assumed to still be changing.
        let recent = activity > 0 && self.now.wall_ms - activity * 1000 < PREVIEW_ACTIVE_MS;
        let fresh = self.preview.cache.get(id).is_some_and(|e| {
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
        let Some(id) = self.preview.target.clone() else {
            return;
        };
        let Some(s) = self.session(&id) else {
            return;
        };
        let Some(p) = self.pane(s).filter(|p| !p.dead) else {
            return;
        };
        let activity_ms = p.activity * 1000;
        let recent = self.now.wall_ms - activity_ms < PREVIEW_ACTIVE_MS;
        let incomplete = self
            .preview
            .cache
            .get(&id)
            .is_some_and(|e| e.captured_at_ms < activity_ms + 1000);
        if recent || incomplete {
            self.preview.due = Some(self.now.mono + PREVIEW_REFRESH);
        }
    }

    fn sync_preview(&mut self, fx: &mut Vec<Effect>) {
        let target = self.selected_session().map(|s| s.id.clone());
        if self.preview_lines().is_none() {
            self.preview.target = target;
            self.preview.due = None;
            return;
        }
        if target != self.preview.target {
            self.preview.target = target;
            self.preview.due = self
                .preview
                .target
                .as_ref()
                .map(|_| self.now.mono + PREVIEW_DEBOUNCE);
        }
        if let Some((_, since)) = &self.preview.in_flight {
            if self.now.mono.saturating_duration_since(*since) >= PREVIEW_IN_FLIGHT_TIMEOUT {
                self.preview.in_flight = None;
                self.preview.due = Some(self.now.mono);
            }
        }
        let due = self.preview.due.is_some_and(|d| d <= self.now.mono);
        if !due || self.preview.in_flight.is_some() {
            return;
        }
        self.preview.due = None;
        let Some(id) = self.preview.target.clone() else {
            return;
        };
        if !self.preview_needs_capture(&id) {
            self.schedule_refresh();
            return;
        }
        let (Some(s), Some(lines)) = (self.session(&id), self.preview_lines()) else {
            return;
        };
        let activity = self.pane(s).map_or(0, |p| p.activity);
        fx.push(Effect::Capture(CaptureRequest {
            id: id.clone(),
            tmux_session: s.tmux_session.clone(),
            lines,
            activity,
        }));
        self.preview.in_flight = Some((id, self.now.mono));
    }

    fn on_preview(&mut self, p: PreviewUpdate) {
        self.preview.in_flight = None;
        let (lines, error) = match p.result {
            Ok(l) => (l, None),
            Err(e) => (Vec::new(), Some(e)),
        };
        let is_target = self.preview.target.as_deref() == Some(p.id.as_str());
        self.preview.cache.insert(
            p.id,
            PreviewEntry {
                lines,
                error,
                activity: p.activity,
                captured_at_ms: p.captured_at_ms,
                requested: p.lines,
                recorded: p.recorded,
            },
        );
        if self.preview.cache.len() > PREVIEW_CACHE_MAX {
            let keep = self.preview.target.clone();
            let oldest = self
                .preview
                .cache
                .iter()
                .filter(|(id, _)| Some(*id) != keep.as_ref())
                .min_by_key(|(_, e)| e.captured_at_ms)
                .map(|(id, _)| id.clone());
            if let Some(id) = oldest {
                self.preview.cache.remove(&id);
            }
        }
        if is_target {
            self.dirty = true;
            self.schedule_refresh();
        } else if self.preview.target.is_some() && self.preview.due.is_none() {
            // The selection moved on while capturing (and has settled).
            self.preview.due = Some(self.now.mono);
        }
    }

    // ----- actions ------------------------------------------------------------

    fn run(
        &mut self,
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
        self.actions.insert(
            req,
            InFlight {
                label,
                session: pending.map(|(id, _)| id.to_string()),
                quiet,
                deleted_group,
                renamed_group,
            },
        );
        if let Some((id, what)) = pending {
            self.pending.insert(id.to_string(), what.to_string());
        }
        fx.push(Effect::Run(ActionRequest { req, action }));
        self.dirty = true;
        req
    }

    fn on_action_done(&mut self, o: ActionOutcome, fx: &mut Vec<Effect>) {
        let info = self.actions.remove(&o.req);
        if let Some(id) = info.as_ref().and_then(|i| i.session.as_ref()) {
            self.pending.remove(id);
        }
        let label = info
            .as_ref()
            .map(|i| i.label.clone())
            .unwrap_or_else(|| "action".into());
        let quiet = info.as_ref().is_some_and(|i| i.quiet);
        let mut shown_in_dialog = false;
        if let Mode::Dialog(d) = &mut self.mode {
            if d.busy() == Some(o.req) {
                match &o.result {
                    Ok(_) => self.mode = Mode::Normal,
                    Err(e) => {
                        d.fail(e.clone());
                        shown_in_dialog = true;
                    }
                }
            }
        }
        match o.result {
            Ok(ok) => {
                if let Some((from, to)) = info.as_ref().and_then(|i| i.renamed_group.clone()) {
                    self.group_renamed(from, to);
                }
                if let Some(g) = info.and_then(|i| i.deleted_group) {
                    // Gone: a group created later under the same name
                    // starts from its own stored state.
                    self.known_groups.remove(&g);
                    if self.collapsed.remove(&Some(g)) {
                        self.rebuild(self.selected_key(), Fallback::Clamp);
                    }
                }
                if let Some(id) = ok.select {
                    self.select_on_appear = Some(id);
                }
                if let Some(m) = ok.message {
                    let level = if ok.warning { Level::Error } else { Level::Ok };
                    self.flash(m, level);
                }
                if let Some(id) = ok.attach {
                    fx.push(Effect::Attach(id));
                }
            }
            Err(e) => {
                if !shown_in_dialog {
                    self.flash(format!("{label} failed: {e}"), Level::Error);
                }
            }
        }
        if !quiet {
            fx.push(Effect::RefreshStatus);
        }
        self.dirty = true;
    }

    /// The per-session busy guard: while an action on session `id` is in
    /// flight, a second one (a double key press, `s` then Enter, …) would
    /// only fail or race it. Says so and returns true in that case.
    fn refuse_if_busy(&mut self, id: &str) -> bool {
        let Some(text) = self.busy_message(id) else {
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
        let Some(s) = self.selected_session() else {
            self.flash("select a session first".into(), Level::Info);
            return;
        };
        let (id, title) = (s.id.clone(), s.title.clone());
        if self.refuse_if_busy(&id) {
            return;
        }
        self.run(
            make(id.clone()),
            format!("{verb} {title}"),
            Some((&id, ing)),
            fx,
        );
    }

    // ----- keys -----------------------------------------------------------------

    fn on_key(&mut self, k: KeyEvent, fx: &mut Vec<Effect>) {
        if k.kind == KeyEventKind::Release {
            return;
        }
        if k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL) {
            fx.push(Effect::Quit);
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
            Mode::Dialog(Dialog::Rename(p) | Dialog::Move(p) | Dialog::RenameGroup(p))
                if p.busy.is_none() =>
            {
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
            Cmd::Quit => fx.push(Effect::Quit),
            // the filter input's actions (see key_filter)
            Cmd::FilterDown | Cmd::FilterUp | Cmd::FilterKeep | Cmd::FilterClear => {}
        }
    }

    fn toggle_archived(&mut self) {
        self.show_archived = !self.show_archived;
        let n = self
            .all_sessions
            .iter()
            .filter(|s| s.archived_at.is_some())
            .count();
        self.refilter();
        self.rebuild(self.selected_key(), Fallback::Clamp);
        let text = if self.show_archived {
            format!("showing archived sessions ({n})")
        } else {
            "archived sessions hidden".to_string()
        };
        self.flash(text, Level::Info);
    }

    /// Key `v`: confirm, then restart what `recover` would restart.
    fn open_recover(&mut self) {
        let n = self.recover.count;
        if n == 0 {
            self.flash("nothing to recover".into(), Level::Info);
            return;
        }
        let what = if self.recover.after_server_exit {
            "were running before the last server exit"
        } else {
            "should be running but are not"
        };
        self.mode = Mode::Dialog(Dialog::Confirm(Confirm {
            kind: ConfirmKind::Recover(n),
            title: "Recover sessions".into(),
            message: format!(
                "{n} session(s) {what}. Restart them one at a time (Claude resumes its \
                 conversation)? Sessions that died within 15 s twice in a row stay stopped."
            ),
            default_yes: true,
        }));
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
                let last = keys::ACTIONS.len() - 1;
                match keys::screen_cmd(key) {
                    Some(ScreenCmd::Close) => return,
                    Some(ScreenCmd::Up) => v.selected = v.selected.saturating_sub(1),
                    Some(ScreenCmd::Down) => v.selected = (v.selected + 1).min(last),
                    Some(ScreenCmd::PageUp) => v.selected = v.selected.saturating_sub(KEYS_PAGE),
                    Some(ScreenCmd::PageDown) => v.selected = (v.selected + KEYS_PAGE).min(last),
                    Some(ScreenCmd::Top) => v.selected = 0,
                    Some(ScreenCmd::Bottom) => v.selected = last,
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
        if !key.supported() || key.is_reserved() {
            v.notice = Some((format!("{name} cannot be bound"), Level::Error));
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
        match self.keymap.lookup(cmd.scope(), key) {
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

    fn set_collapsed(&mut self, name: Option<String>, collapsed: bool, fx: &mut Vec<Effect>) {
        if self.filtering() {
            self.flash(
                "groups stay expanded while a filter is active".into(),
                Level::Info,
            );
            return;
        }
        let changed = if collapsed {
            self.collapsed.insert(name.clone())
        } else {
            self.collapsed.remove(&name)
        };
        self.rebuild(Some(RowKey::Group(name.clone())), Fallback::Clamp);
        if changed {
            if let Some(g) = name {
                let label = format!("save group {g}");
                self.run(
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

    fn collapse_selected(&mut self, fx: &mut Vec<Effect>) {
        match self.selected_row().cloned() {
            Some(Row::Group {
                name,
                collapsed: false,
                ..
            }) => self.set_collapsed(name, true, fx),
            Some(Row::Session { index, .. }) => {
                let group = self.sessions.get(index).and_then(|s| s.group.clone());
                // Only groups with a header can collapse.
                if self.find(&RowKey::Group(group.clone())).is_some() {
                    self.set_collapsed(group, true, fx);
                }
            }
            _ => {}
        }
    }

    fn expand_selected(&mut self, fx: &mut Vec<Effect>) {
        if let Some(Row::Group {
            name,
            collapsed: true,
            ..
        }) = self.selected_row().cloned()
        {
            self.set_collapsed(name, false, fx);
        }
    }

    fn toggle_selected_group(&mut self, fx: &mut Vec<Effect>) {
        if let Some(Row::Group {
            name, collapsed, ..
        }) = self.selected_row().cloned()
        {
            self.set_collapsed(name, !collapsed, fx);
        }
    }

    /// Select the next session that needs attention, expanding its group if
    /// it is collapsed.
    fn jump_waiting(&mut self, fx: &mut Vec<Effect>) {
        let n = self.rows.len();
        for off in 1..=n {
            let i = (self.selected + off) % n;
            if let Row::Session { index, .. } = &self.rows[i] {
                if self
                    .sessions
                    .get(*index)
                    .is_some_and(|s| s.status == Status::Waiting)
                {
                    self.move_to(i);
                    return;
                }
            }
        }
        let how = rows::filter_mode(&self.sessions, &self.filter);
        let hidden = self
            .sessions
            .iter()
            .find(|s| {
                s.status == Status::Waiting
                    && self.collapsed.contains(&s.group)
                    && rows::matches(s, &self.filter, how)
            })
            .map(|s| (s.id.clone(), s.group.clone()));
        match hidden {
            Some((id, group)) => {
                self.set_collapsed(group, false, fx);
                if let Some(i) = self.find(&RowKey::Session(id)) {
                    self.move_to(i);
                }
            }
            None => self.flash("no session is waiting".into(), Level::Info),
        }
    }

    // ----- enter / attach -----------------------------------------------------

    fn enter(&mut self, fx: &mut Vec<Effect>) {
        match self.selected_row().cloned() {
            Some(Row::Group { .. }) => self.toggle_selected_group(fx),
            Some(Row::Session { index, .. }) => {
                let Some(s) = self.sessions.get(index) else {
                    return;
                };
                // By the pane, not the status word: an error reported while
                // the process still runs is attached to (to see what went
                // wrong); starting it would be refused (already running).
                match self.enter_action(s) {
                    EnterAction::Attach => fx.push(Effect::Attach(s.id.clone())),
                    EnterAction::StartAttach => {
                        let id = s.id.clone();
                        let message =
                            format!("'{}' is {}. Start it and attach?", s.title, s.status);
                        self.mode = Mode::Dialog(Dialog::Confirm(Confirm {
                            kind: ConfirmKind::StartAttach(id),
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
        let sel = self.selected_session();
        let path = sel
            .map(|s| s.path.clone())
            .or_else(|| self.settings.cwd.clone())
            .unwrap_or_default();
        let path = crate::tui::text::tilde(&path, self.settings.home.as_deref());
        let group = match self.selected_row() {
            Some(Row::Group { name, .. }) => name.clone(),
            _ => sel.and_then(|s| s.group.clone()),
        }
        .or_else(|| self.settings.scope_group.clone());
        let tool = self
            .settings
            .tools
            .iter()
            .position(|t| *t == self.settings.default_tool)
            .unwrap_or(0);
        self.mode = Mode::Dialog(Dialog::New(NewForm {
            path: TextInput::new(&path),
            title: TextInput::default(),
            group: TextInput::new(group.as_deref().unwrap_or("")),
            tool,
            account: 0,
            start: true,
            focus: NewField::Title,
            error: None,
            busy: None,
            parent,
        }));
    }

    /// The selected session if it can be forked; otherwise says why not.
    fn fork_source(&mut self) -> Option<(String, String, Option<String>)> {
        let Some(s) = self.selected_session() else {
            self.flash("select the session to fork".into(), Level::Info);
            return None;
        };
        if let Some(why) = s.fork_refusal() {
            self.flash(why, Level::Info);
            return None;
        }
        Some((s.id.clone(), s.title.clone(), s.group.clone()))
    }

    /// `f`: fork the selected session with the defaults and start the fork
    /// (in the background); the selection moves to it once it is listed.
    fn quick_fork(&mut self, fx: &mut Vec<Effect>) {
        let Some((id, title, _)) = self.fork_source() else {
            return;
        };
        let req = ForkRequest {
            source: id,
            title: None,
            group: None,
            start: true,
        };
        self.run(Action::Fork(req), format!("fork {title}"), None, fx);
        self.flash(format!("forking {title}…"), Level::Info);
    }

    /// `F`: the fork dialog, its name and group prefilled.
    fn open_fork(&mut self) {
        let Some((id, title, group)) = self.fork_source() else {
            return;
        };
        let name = crate::core::manager::default_fork_title(&title);
        self.mode = Mode::Dialog(Dialog::Fork(ForkForm {
            source: (id, title),
            title: TextInput::new(&name),
            group: TextInput::new(group.as_deref().unwrap_or("")),
            start: true,
            focus: ForkField::Title,
            error: None,
            busy: None,
        }));
    }

    fn open_delete(&mut self) {
        if let Some(Row::Group { name, total, .. }) = self.selected_row() {
            let Some(name) = name.clone() else {
                self.flash("select a session or a group".into(), Level::Info);
                return;
            };
            let message = if *total == 0 {
                format!("Delete the empty group '{name}'?")
            } else {
                format!(
                    "Delete the group '{name}'? Its {total} session(s) are kept and become ungrouped."
                )
            };
            self.mode = Mode::Dialog(Dialog::Confirm(Confirm {
                kind: ConfirmKind::DeleteGroup(name),
                title: "Delete group".into(),
                message,
                default_yes: true,
            }));
            return;
        }
        let Some(s) = self.selected_session() else {
            self.flash("select a session first".into(), Level::Info);
            return;
        };
        let id = s.id.clone();
        // (the delete kills a live pane whatever the status says)
        let message = if s.status.is_live() {
            format!(
                "Delete '{}'? It is {}: its tmux session is killed and its data removed.",
                s.title, s.status
            )
        } else if self.pane_live(s) {
            format!(
                "Delete '{}'? It is {} but its pane is still live: its tmux session is killed \
                 and its data removed.",
                s.title, s.status
            )
        } else {
            format!("Delete '{}'? Its data is removed.", s.title)
        };
        if self.refuse_if_busy(&id) {
            return;
        }
        self.mode = Mode::Dialog(Dialog::Confirm(Confirm {
            kind: ConfirmKind::Delete(id),
            title: "Delete session".into(),
            message,
            default_yes: true,
        }));
    }

    fn open_rename(&mut self) {
        if let Some(Row::Group { name, .. }) = self.selected_row() {
            let name = name.clone().unwrap_or_default();
            self.mode = Mode::Dialog(Dialog::RenameGroup(Prompt {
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
        let Some(s) = self.selected_session() else {
            self.flash("select a session first".into(), Level::Info);
            return;
        };
        self.mode = Mode::Dialog(Dialog::Rename(Prompt {
            id: s.id.clone(),
            session_title: s.title.clone(),
            input: TextInput::new(&s.title),
            error: None,
            busy: None,
            completion: None,
        }));
    }

    fn open_move(&mut self) {
        let Some(s) = self.selected_session() else {
            self.flash("select a session first".into(), Level::Info);
            return;
        };
        self.mode = Mode::Dialog(Dialog::Move(Prompt {
            id: s.id.clone(),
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
        // The busy guard already ran when these dialogs opened; checked
        // again so that no path around it can queue a second action.
        if let ConfirmKind::Delete(id) | ConfirmKind::StartAttach(id) = &c.kind {
            if self.refuse_if_busy(id) {
                return;
            }
        }
        match c.kind {
            ConfirmKind::Delete(id) => {
                let label = format!("delete {}", self.title_of(&id));
                self.run(
                    Action::Delete(id.clone()),
                    label,
                    Some((&id, "deleting")),
                    fx,
                );
            }
            ConfirmKind::DeleteGroup(name) => {
                // The collapsed state goes once the delete succeeded.
                let label = format!("delete group {name}");
                self.run(Action::DeleteGroup(name), label, None, fx);
            }
            ConfirmKind::StartAttach(id) => {
                let label = format!("start {}", self.title_of(&id));
                self.run(
                    Action::StartThenAttach(id.clone()),
                    label,
                    Some((&id, "starting")),
                    fx,
                );
            }
            ConfirmKind::Recover(n) => {
                let group = self.settings.scope_group.clone();
                self.run(Action::Recover { group }, "recover".into(), None, fx);
                self.flash(format!("recovering {n} session(s)…"), Level::Info);
            }
        }
    }

    fn key_rename(&mut self, k: KeyEvent, mut p: Prompt, fx: &mut Vec<Effect>) {
        match k.code {
            KeyCode::Esc => return,
            KeyCode::Enter => {
                let title = p.input.value().trim().to_string();
                if title.is_empty() {
                    p.error = Some("the title must not be empty".into());
                } else if title == p.session_title {
                    return; // unchanged: just close
                } else {
                    let label = format!("rename {}", p.session_title);
                    let req = self.run(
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

    fn key_rename_group(&mut self, k: KeyEvent, mut p: Prompt, fx: &mut Vec<Effect>) {
        match k.code {
            KeyCode::Esc => return,
            KeyCode::Enter => {
                let to = p.input.value().trim().to_string();
                if to.is_empty() {
                    p.error = Some("the group name must not be empty".into());
                } else if to == p.id {
                    return; // unchanged: just close
                } else {
                    let from = Some(p.id.clone()).filter(|f| !f.is_empty());
                    let label = match &from {
                        Some(f) => format!("rename group {f}"),
                        None => "group the ungrouped sessions".into(),
                    };
                    let req = self.run(Action::RenameGroup { from, to }, label, None, fx);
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
    fn group_renamed(&mut self, from: Option<String>, to: String) {
        let key = match self.selected_key() {
            Some(RowKey::Group(g)) if g == from => Some(RowKey::Group(Some(to.clone()))),
            k => k,
        };
        for s in &mut self.all_sessions {
            if s.group == from {
                s.group = Some(to.clone());
            }
        }
        self.refilter();
        if let Some(from) = from {
            if self.groups.iter().any(|g| g.name == to) {
                self.groups.retain(|g| g.name != from);
            } else if let Some(g) = self.groups.iter_mut().find(|g| g.name == from) {
                g.name = to.clone();
            }
            if self.known_groups.remove(&from) {
                self.known_groups.insert(to.clone());
            }
            if self.collapsed.remove(&Some(from.clone())) {
                self.collapsed.insert(Some(to.clone()));
            }
            if self.settings.scope_group.as_deref() == Some(from.as_str()) {
                self.settings.scope_group = Some(to);
            }
        }
        self.rebuild(key, Fallback::Clamp);
    }

    fn group_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.groups.iter().map(|g| g.name.clone()).collect();
        for s in &self.sessions {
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
            KeyCode::Enter => {
                let g = p.input.value().trim().to_string();
                let group = (!g.is_empty()).then_some(g);
                let label = format!("move {}", p.session_title);
                let req = self.run(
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
                let all = self.group_names();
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
        let choices = |field: NewField, s: &Settings| match field {
            NewField::Tool => s.tools.len(),
            NewField::Account => s.accounts.len() + 1,
            _ => 2,
        };
        match k.code {
            KeyCode::Esc => return,
            KeyCode::Enter => {
                let path = f.path.value().trim().to_string();
                if path.is_empty() {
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
                        tool: self
                            .settings
                            .tools
                            .get(f.tool)
                            .cloned()
                            .unwrap_or_else(|| self.settings.default_tool.clone()),
                        account: f
                            .account
                            .checked_sub(1)
                            .and_then(|i| self.settings.accounts.get(i).cloned()),
                        start: f.start,
                        parent: f.parent.as_ref().map(|(id, _)| id.clone()),
                    };
                    let label = "create session".to_string();
                    let id = self.run(Action::Add(req), label, None, fx);
                    f.busy = Some(id);
                    f.error = None;
                }
            }
            KeyCode::Tab | KeyCode::Down => f.focus = f.focus.next(),
            KeyCode::BackTab | KeyCode::Up => f.focus = f.focus.prev(),
            code => match f.focus {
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
                    let n = choices(field, &self.settings).max(1);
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
                f.busy = Some(self.run(Action::Fork(req), label, None, fx));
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

#[cfg(test)]
mod tests;
