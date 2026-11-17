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

use crate::core::config::Config;
use crate::core::death::DeathRecord;
use crate::core::model::{Group, Session, Status};
use crate::core::recover::RecoverSummary;
use crate::core::tmux::{PaneInfo, TmuxSnapshot};
use crate::tui::input::TextInput;
use crate::tui::layout;
use crate::tui::rows::{self, Row, RowKey};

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
}

impl Settings {
    pub fn from_config(config: &Config) -> Settings {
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
    /// Start, then attach once started.
    StartThenAttach(String),
    /// Persist a group's collapsed flag (no message on success).
    SetCollapsed {
        group: String,
        collapsed: bool,
    },
    /// Delete a group; its sessions become ungrouped.
    DeleteGroup(String),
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
}

// ----- modes and dialogs ---------------------------------------------------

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

/// A one-line prompt about one session (rename, move).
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NewField {
    Path,
    Title,
    Group,
    Tool,
    Account,
    Start,
}

impl NewField {
    pub const ALL: [NewField; 6] = [
        NewField::Path,
        NewField::Title,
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Dialog {
    Confirm(Confirm),
    New(NewForm),
    Rename(Prompt),
    Move(Prompt),
}

impl Dialog {
    fn busy(&self) -> Option<u64> {
        match self {
            Dialog::Confirm(_) => None,
            Dialog::New(f) => f.busy,
            Dialog::Rename(p) | Dialog::Move(p) => p.busy,
        }
    }

    fn fail(&mut self, e: String) {
        match self {
            Dialog::Confirm(_) => {}
            Dialog::New(f) => {
                f.busy = None;
                f.error = Some(e);
            }
            Dialog::Rename(p) | Dialog::Move(p) => {
                p.busy = None;
                p.error = Some(e);
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    Normal,
    /// Editing the incremental filter.
    Filter(TextInput),
    Help,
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
}

impl App {
    pub fn new(settings: Settings, size: (u16, u16), now: Now) -> App {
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
        }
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
        self.actions.insert(
            req,
            InFlight {
                label,
                session: pending.map(|(id, _)| id.to_string()),
                quiet,
                deleted_group,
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
        let Some(p) = self.pending.get(id) else {
            return false;
        };
        let text = format!("{} is busy ({p}…)", self.title_of(id));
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
            Mode::Help => {}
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
            Mode::Dialog(Dialog::Rename(p) | Dialog::Move(p)) if p.busy.is_none() => {
                p.input.insert_str(text);
                p.error = None;
            }
            _ => {}
        }
        self.dirty = true;
    }

    fn key_normal(&mut self, k: KeyEvent, fx: &mut Vec<Effect>) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let page = isize::try_from(self.list_height().max(1)).unwrap_or(1);
        match k.code {
            KeyCode::Char('d') if ctrl => self.move_by((page / 2).max(1)),
            KeyCode::Char('u') if ctrl => self.move_by(-(page / 2).max(1)),
            KeyCode::Char('n') if ctrl => self.move_by(1),
            KeyCode::Char('p') if ctrl => self.move_by(-1),
            _ if ctrl => {}
            KeyCode::Char('q') => fx.push(Effect::Quit),
            KeyCode::Char('j') | KeyCode::Down => self.move_by(1),
            KeyCode::Char('k') | KeyCode::Up => self.move_by(-1),
            KeyCode::Char('g') | KeyCode::Home => self.move_to(0),
            KeyCode::Char('G') | KeyCode::End => self.move_to(usize::MAX),
            KeyCode::PageDown => self.move_by(page),
            KeyCode::PageUp => self.move_by(-page),
            KeyCode::Char('h') | KeyCode::Left => self.collapse_selected(fx),
            KeyCode::Char('l') | KeyCode::Right => self.expand_selected(fx),
            KeyCode::Char(' ') => self.toggle_selected_group(fx),
            KeyCode::Enter => self.enter(fx),
            KeyCode::Char('n') => self.open_new(None),
            KeyCode::Char('c') => match self.selected_session() {
                Some(s) => {
                    let parent = (s.id.clone(), s.title.clone());
                    self.open_new(Some(parent));
                }
                None => self.flash(
                    "select the session that should be the parent".into(),
                    Level::Info,
                ),
            },
            KeyCode::Char('A') => self.toggle_archived(),
            KeyCode::Char('v') => self.open_recover(),
            KeyCode::Char('s') => self.session_action(Action::Start, "start", "starting", fx),
            KeyCode::Char('x') => self.session_action(Action::Stop, "stop", "stopping", fx),
            KeyCode::Char('r') => {
                self.session_action(Action::Restart, "restart", "restarting", fx);
            }
            KeyCode::Char('a') => self.session_action(Action::Ack, "acknowledge", "ack", fx),
            KeyCode::Char('d') | KeyCode::Delete => self.open_delete(),
            KeyCode::Char('R') => self.open_rename(),
            KeyCode::Char('m') => self.open_move(),
            KeyCode::Char('/') => self.mode = Mode::Filter(TextInput::new(&self.filter)),
            KeyCode::Tab => self.cycle_status(1),
            KeyCode::BackTab => self.cycle_status(STATUS_CYCLE.len() - 1),
            KeyCode::Char('?') => self.mode = Mode::Help,
            KeyCode::Char('w') => self.jump_waiting(fx),
            KeyCode::Esc if self.filtering() => {
                self.filter.clear();
                self.status_filter = None;
                self.rebuild(self.selected_key(), Fallback::FirstSession);
            }
            _ => {}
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
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match k.code {
            KeyCode::Esc => {
                self.filter.clear();
                self.rebuild(self.selected_key(), Fallback::FirstSession);
                return;
            }
            KeyCode::Enter => return, // keep the filter, back to normal mode
            KeyCode::Down | KeyCode::Tab => self.move_by(1),
            KeyCode::Up | KeyCode::BackTab => self.move_by(-1),
            KeyCode::Char('n') if ctrl => self.move_by(1),
            KeyCode::Char('p') if ctrl => self.move_by(-1),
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
                if s.status.is_live() {
                    fx.push(Effect::Attach(s.id.clone()));
                } else {
                    let id = s.id.clone();
                    let message = format!("'{}' is {}. Start it and attach?", s.title, s.status);
                    if self.refuse_if_busy(&id) {
                        return;
                    }
                    self.mode = Mode::Dialog(Dialog::Confirm(Confirm {
                        kind: ConfirmKind::StartAttach(id),
                        title: "Start session".into(),
                        message,
                        default_yes: true,
                    }));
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
            focus: NewField::Path,
            error: None,
            busy: None,
            parent,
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
                default_yes: false,
            }));
            return;
        }
        let Some(s) = self.selected_session() else {
            self.flash("select a session first".into(), Level::Info);
            return;
        };
        let id = s.id.clone();
        let live = s.status.is_live();
        let message = if live {
            format!(
                "Delete '{}'? It is {}: its tmux session is killed and its data removed.",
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
            default_yes: false,
        }));
    }

    fn open_rename(&mut self) {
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
            Dialog::Rename(p) => self.key_rename(k, p, fx),
            Dialog::Move(p) => self.key_move(k, p, fx),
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
}

#[cfg(test)]
mod tests;
