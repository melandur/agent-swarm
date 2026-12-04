//! High-level session operations — the API front ends (CLI, TUI) use.
//!
//! All methods live on [`Context`]. Methods taking `id` expect an exact
//! session id; use [`Context::resolve`] to turn user input (id, id prefix,
//! title or `group/title`) into a [`Session`] first.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::core::Context;
use crate::core::config::LaunchAs;
use crate::core::db::NewDeath;
use crate::core::death::{self, DeathRecord};
use crate::core::error::{Error, Result};
use crate::core::hook::DETAIL_TURN_COMPLETE;
use crate::core::identity;
use crate::core::launch::{self, LaunchInputs, LaunchMode};
use crate::core::model::{Group, InboxItem, Session, Status, StatusSource, Tool};
use crate::core::systemd;
use crate::core::tmux::{
    NewSessionInfo, NewSessionSpec, ServerOptions, Tmux, TmuxError, TypingTarget,
};
use crate::core::util::{self, now_ms, short_id};

/// How the dedicated tmux server would be started now
/// ([`Context::server_launch_plan`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchPlan {
    /// `Scope` or `Direct` (never `Auto`).
    pub mode: LaunchAs,
    /// The transient scope's name, for `Scope`.
    pub unit: Option<String>,
    /// Command prefix for tmux (empty: direct).
    pub wrap: Vec<String>,
    /// Why it is direct, when it is.
    pub note: Option<String>,
    /// Starting is impossible (`launch_as = "scope"` without systemd).
    pub error: Option<String>,
}

/// Capture by tmux session name, mapping "no such session/server" to
/// [`Error::NotRunning`] (the TUI preview uses this with its own [`Tmux`]).
pub fn capture_tmux(tmux: &Tmux, tmux_name: &str, lines: usize, escapes: bool) -> Result<String> {
    match tmux.capture_pane(tmux_name, lines, escapes) {
        Ok(t) => Ok(t),
        Err(TmuxError::SessionNotFound(_) | TmuxError::NoServer(_)) => {
            Err(Error::NotRunning(tmux_name.to_string()))
        }
        Err(e) => Err(e.into()),
    }
}

/// Request for [`Context::add_session`].
#[derive(Debug, Clone, Default)]
pub struct NewSession {
    /// Working directory (must exist; `~` is expanded).
    pub path: PathBuf,
    /// Defaults to the directory name (de-duplicated within the group with
    /// `-2`, `-3`, ...).
    pub title: Option<String>,
    pub group: Option<String>,
    /// "claude", "shell" or a configured tool; defaults to `default_tool`.
    pub tool: Option<String>,
    /// Defaults to `default_account` for claude sessions.
    pub account: Option<String>,
    /// Parent session (id, id prefix, title or `group/title`). When `None` and
    /// `no_parent` is false, the current session (`$AGENT_SWARM_SESSION_ID`)
    /// becomes the parent.
    pub parent: Option<String>,
    pub no_parent: bool,
}

/// Request for [`Context::fork_session`]. The fork gets the source's path,
/// tool and account; no parent (a fork is a peer of its source, not its
/// child: nothing it does reaches the source's inbox).
#[derive(Debug, Clone, Default)]
pub struct ForkOptions {
    /// Defaults to `<source title>-fork` (de-duplicated within the group
    /// with `-2`, `-3`, ...); an explicit title must be free in the group.
    pub title: Option<String>,
    /// `None`: the source's group; `Some(None)`: ungrouped.
    pub group: Option<Option<String>>,
}

/// Suffix of a fork's default title.
pub const FORK_SUFFIX: &str = "-fork";

/// A fork's default title, before de-duplication: `<source title>-fork`
/// (the source title shortened to keep it within the title limit).
pub fn default_fork_title(source_title: &str) -> String {
    crate::core::db::with_suffix(source_title, FORK_SUFFIX, MAX_TITLE)
}

/// Filter for [`Context::list_sessions`].
#[derive(Debug, Clone, Default)]
pub struct ListFilter {
    pub include_archived: bool,
    pub group: Option<String>,
    pub status: Option<Status>,
}

/// Partial update for [`Context::update_session`].
#[derive(Debug, Clone, Default)]
pub struct SessionUpdate {
    pub title: Option<String>,
    /// `Some(None)` removes the session from its group.
    pub group: Option<Option<String>>,
    /// `Some(true)` archives, `Some(false)` unarchives.
    pub archived: Option<bool>,
}

/// Result of [`Context::launch_session`].
#[derive(Debug, Clone)]
pub struct LaunchOutcome {
    pub session: Session,
    /// True when a message was given and sent.
    pub message_sent: bool,
    /// Why the message was not sent, if it was not.
    pub note: Option<String>,
    /// The session was created, but starting it failed (why); then no
    /// message was sent and `session` is the created, stopped session.
    pub start_error: Option<String>,
}

const MAX_TITLE: usize = crate::core::db::MAX_TITLE_CHARS;

/// Shortest id prefix [`resolve_in`] accepts.
pub const MIN_ID_PREFIX: usize = 4;

/// How long a leftover process of the same session may keep its
/// conversation open before a start gives up.
const OWN_HOLDER_WAIT: Duration = Duration::from_secs(5);

/// A transcript written this recently by someone other than this session
/// is taken as open elsewhere.
const TRANSCRIPT_RECENT_MS: i64 = 120_000;

/// How long after its launch ended this session's own process may still
/// have written its transcript (flushing on exit).
const OWN_FLUSH_MS: i64 = 30_000;

fn validate_title(t: &str) -> Result<String> {
    let t = t.trim();
    if t.is_empty() {
        return Err(Error::Invalid("title must not be empty".into()));
    }
    if t.chars().any(char::is_control) {
        return Err(Error::Invalid(
            "title must not contain control characters".into(),
        ));
    }
    if t.chars().count() > MAX_TITLE {
        return Err(Error::Invalid(format!(
            "title is longer than {MAX_TITLE} characters"
        )));
    }
    Ok(t.to_string())
}

fn validate_group(g: &str) -> Result<String> {
    let g = g.trim();
    if g.is_empty() {
        return Err(Error::Invalid("group name must not be empty".into()));
    }
    if g.chars().any(char::is_control) {
        return Err(Error::Invalid(
            "invalid group name: it must not contain control characters".into(),
        ));
    }
    if g.len() > MAX_GROUP_BYTES {
        return Err(Error::Invalid(format!(
            "invalid group name: it is {} bytes long, the limit is {MAX_GROUP_BYTES} bytes \
             (UTF-8)",
            g.len()
        )));
    }
    Ok(g.to_string())
}

/// Longest group name, in bytes (UTF-8).
const MAX_GROUP_BYTES: usize = 100;

/// A group name as given by the user, compared the way it was stored
/// (names are trimmed when created).
pub fn normalize_group(g: &str) -> &str {
    g.trim()
}

/// Pure session lookup: exact id or tmux session name; then the exact
/// title, `<group>/<title>` or (ungrouped) `/<title>`; then a unique id
/// prefix; then the same names case-insensitively. Titles are unique only
/// within a group, so a bare title can match several sessions: that, like
/// any ambiguity, is an error listing the candidates as `<group>/<title>`
/// with their short ids (never one picked silently). Titles and groups may
/// contain `/`: every way of reading the query counts, so `a/b/c` names
/// title `c` in group `a/b`, title `b/c` in group `a`, or the title
/// `a/b/c` itself; more than one of them is ambiguous (the id always
/// works).
///
/// A query in the form of a complete session id (a uuid, in any letter
/// case) is matched against ids and tmux names only, never against
/// titles: a session deleted since the caller looked (another machine's
/// TUI, a script) is "not found", never another session whose title
/// happens to be that id string. Such a session stays reachable by its own
/// id and by `<group>/<title>`.
pub fn resolve_in(sessions: &[Session], query: &str) -> Result<Session> {
    let q = query.trim();
    if q.is_empty() {
        return Err(Error::SessionNotFound(query.to_string()));
    }
    if let Some(id) = crate::core::procscan::as_uuid(q) {
        return sessions
            .iter()
            .find(|s| s.id.eq_ignore_ascii_case(&id) || s.tmux_session == q)
            .cloned()
            .ok_or_else(|| Error::SessionNotFound(q.to_string()));
    }
    let pick = |matches: Vec<&Session>| -> Option<Result<Session>> {
        match matches.len() {
            0 => None,
            1 => Some(Ok(matches[0].clone())),
            _ => Some(Err(Error::Ambiguous {
                query: q.to_string(),
                candidates: matches
                    .iter()
                    .map(|s| (s.id.clone(), s.qualified_title()))
                    .collect(),
            })),
        }
    };
    if let Some(s) = sessions.iter().find(|s| s.id == q || s.tmux_session == q) {
        return Ok(s.clone());
    }
    if let Some(r) = pick(
        sessions
            .iter()
            .filter(|s| s.title == q || s.qualified_title() == q)
            .collect(),
    ) {
        return r;
    }
    // An id prefix needs a few characters: `rm -f 3` must not hit whichever
    // session's id happens to start with "3".
    let lower = q.to_ascii_lowercase();
    if lower.chars().count() >= MIN_ID_PREFIX {
        if let Some(r) = pick(
            sessions
                .iter()
                .filter(|s| s.id.starts_with(&lower))
                .collect(),
        ) {
            return r;
        }
    }
    let lq = q.to_lowercase();
    if let Some(r) = pick(
        sessions
            .iter()
            .filter(|s| s.title.to_lowercase() == lq || s.qualified_title().to_lowercase() == lq)
            .collect(),
    ) {
        return r;
    }
    Err(Error::SessionNotFound(q.to_string()))
}

/// The text `session send` types: prefixed with `[agent-swarm from:<id>]`
/// when the sender is another agent-swarm session and the target is not a
/// shell. Returns (text, sender id if prefixed).
pub fn prefixed_message(
    sender: Option<&Session>,
    target: &Session,
    text: &str,
) -> (String, Option<String>) {
    match sender {
        Some(from) if from.id != target.id && target.tool != Tool::Shell && !text.is_empty() => (
            format!("{} {text}", crate::core::status::from_prefix(&from.id)),
            Some(from.id.clone()),
        ),
        _ => (text.to_string(), None),
    }
}

/// Refuse to resume a Claude conversation another process has open (for
/// example the same session still running in agent-deck): two processes
/// appending to one transcript corrupt it. A leftover process of this same
/// session (a restart racing the old process's exit) is waited for briefly;
/// if it does not exit, the start fails too (never "start anyway").
fn ensure_conversation_free(s: &Session, conv: &str) -> Result<()> {
    let deadline = Instant::now() + OWN_HOLDER_WAIT;
    loop {
        let holders = crate::core::procscan::conversation_holders(conv);
        if let Some(h) = holders
            .iter()
            .find(|h| h.agent_swarm_session.as_deref() != Some(s.id.as_str()))
        {
            return Err(Error::Invalid(format!(
                "Claude conversation {conv} of session '{}' is already open in another process \
                 (pid {}, {}); close it there first (agent-deck?): the same conversation must not \
                 run twice",
                s.title, h.pid, h.program
            )));
        }
        let Some(h) = holders.first() else {
            return Ok(());
        };
        if Instant::now() >= deadline {
            return Err(Error::Invalid(format!(
                "Claude conversation {conv} of session '{}' is still open in this session's \
                 previous process (pid {}, {}), which did not exit within {} s; stop it first \
                 (kill {}): the same conversation must not run twice",
                s.title,
                h.pid,
                h.program,
                OWN_HOLDER_WAIT.as_secs(),
                h.pid
            )));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The newest transcript of conversation `conv` under a Claude config dir
/// (`<dir>/projects/*/<conv>.jsonl`) and its modification time (ms).
fn newest_transcript(config_dir: &Path, conv: &str) -> Option<(PathBuf, i64)> {
    let file = format!("{conv}.jsonl");
    std::fs::read_dir(config_dir.join("projects"))
        .ok()?
        .flatten()
        .map(|e| e.path().join(&file))
        .filter_map(|p| {
            let m = std::fs::metadata(&p).ok()?.modified().ok()?;
            let ms = m
                .duration_since(std::time::UNIX_EPOCH)
                .ok()
                .and_then(|d| i64::try_from(d.as_millis()).ok())?;
            Some((p, ms))
        })
        .max_by_key(|(_, ms)| *ms)
}

/// Session option marking a shell session: its pane-died hook detaches
/// clients whatever the exit status (the user closed the shell).
pub const SHELL_MARKER: &str = "@agent-swarm-shell";

fn shell_marker(tmux_name: &str) -> Vec<String> {
    vec![
        "set-option".into(),
        "-t".into(),
        // set-option takes a pane target: `=name:` (exact), not `=name`
        crate::core::tmux::pane_target(tmux_name),
        SHELL_MARKER.into(),
        "1".into(),
    ]
}

/// A new session row with a fresh id, never started (`stopped`, detail
/// `created`), ungrouped, without account, parent or conversation.
fn created_row(title: String, path: String, tool: Tool) -> Session {
    let id = uuid::Uuid::new_v4().to_string();
    let now = now_ms();
    Session {
        tmux_session: tmux_name_for(&id),
        id,
        title,
        path,
        group: None,
        tool,
        account: None,
        status: Status::Stopped,
        status_source: StatusSource::System,
        status_detail: Some("created".into()),
        status_updated_at: now,
        status_rev: 0,
        tool_session_id: None,
        tool_resumable: false,
        parent_id: None,
        created_at: now,
        last_activity_at: None,
        archived_at: None,
        launch_gen: 0,
        desired_running: false,
        ended_gen: 0,
        started_at: None,
        launch_boot_id: None,
        launch_server_start: None,
        launch_unit: None,
        launch_server_unit: None,
        launch_pane_id: None,
        launch_pane_pid: None,
        launch_pane_start: None,
        fork_from: None,
    }
}

/// tmux session name for a session id.
pub fn tmux_name_for(id: &str) -> String {
    let hex: String = id
        .chars()
        .filter(char::is_ascii_hexdigit)
        .take(12)
        .collect();
    format!("{}{hex}", crate::core::gc::TMUX_SESSION_PREFIX)
}

impl Context {
    // ----- queries --------------------------------------------------------

    /// Sessions from the database (no tmux call; run a status pass first
    /// for fresh statuses).
    pub fn list_sessions(&self, f: &ListFilter) -> Result<Vec<Session>> {
        let group = f.group.as_deref().map(normalize_group);
        Ok(self
            .db
            .list_sessions(f.include_archived)?
            .into_iter()
            .filter(|s| group.is_none_or(|g| s.group.as_deref() == Some(g)))
            .filter(|s| f.status.is_none_or(|st| s.status == st))
            .collect())
    }

    /// Session by exact id.
    pub fn get_session(&self, id: &str) -> Result<Session> {
        self.db
            .get_session(id)?
            .ok_or_else(|| Error::SessionNotFound(id.to_string()))
    }

    /// Resolve user input (id, id prefix, tmux name, title or `group/title`;
    /// see [`resolve_in`]).
    pub fn resolve(&self, query: &str) -> Result<Session> {
        resolve_in(&self.db.list_sessions(true)?, query)
    }

    pub fn children(&self, id: &str) -> Result<Vec<Session>> {
        self.db.children_of(id)
    }

    /// The session this process runs inside, from `$AGENT_SWARM_SESSION_ID`
    /// or, failing that, `$TMUX_PANE` on our tmux server.
    pub fn current_session(&self) -> Result<Option<Session>> {
        if let Ok(id) = std::env::var(launch::ENV_SESSION_ID) {
            if let Some(s) = self.db.get_session(&id)? {
                return Ok(Some(s));
            }
        }
        let on_our_server = std::env::var("TMUX").ok().is_some_and(|t| {
            t.split(',').next() == Some(&*self.tmux.socket_path().to_string_lossy())
        });
        if on_our_server {
            if let Ok(pane) = std::env::var("TMUX_PANE") {
                let out = self.tmux.run(
                    "display-message",
                    &["display-message", "-p", "-t", &pane, "#{session_name}"],
                    None,
                )?;
                let name = out.stdout.trim();
                if out.success() && !name.is_empty() {
                    return Ok(self
                        .db
                        .list_sessions(true)?
                        .into_iter()
                        .find(|s| s.tmux_session == name));
                }
            }
        }
        Ok(None)
    }

    /// Whether the session's tmux session exists with a live pane
    /// ([`crate::core::TmuxSnapshot::pane_live`] on a fresh snapshot),
    /// whatever its status says. Errors when tmux cannot be asked: then
    /// whether it runs is unknown, not "no".
    pub fn is_running(&self, s: &Session) -> Result<bool> {
        Ok(self.tmux.list_panes()?.pane_live(&s.tmux_session))
    }

    // ----- lifecycle ------------------------------------------------------

    /// Register a new session (not started).
    pub fn add_session(&self, req: NewSession) -> Result<Session> {
        let home = util::home_dir();
        let raw = req.path.to_string_lossy();
        let path = util::expand_tilde(&raw, home.as_deref());
        let path = path
            .canonicalize()
            .map_err(|e| Error::Invalid(format!("path {}: {e}", path.display())))?;
        if !path.is_dir() {
            return Err(Error::Invalid(format!(
                "{} is not a directory",
                path.display()
            )));
        }
        let tool_name = req
            .tool
            .clone()
            .unwrap_or_else(|| self.config.default_tool.clone());
        let tool = self
            .config
            .tool_by_name(&tool_name)
            .map_err(Error::Invalid)?;
        let account = match (&req.account, &tool) {
            (Some(a), _) => Some(a.clone()),
            (None, Tool::Claude) => self.config.default_account.clone(),
            (None, _) => None,
        };
        if let Some(a) = &account {
            if !self.config.accounts.contains_key(a) {
                return Err(Error::Invalid(format!(
                    "unknown account '{a}' (define [accounts.{a}] in config)"
                )));
            }
        }
        let group = req.group.as_deref().map(validate_group).transpose()?;
        let all = self.db.list_sessions(true)?;
        let parent_id = match (&req.parent, req.no_parent) {
            (Some(q), _) => Some(resolve_in(&all, q)?.id),
            (None, false) => std::env::var(launch::ENV_SESSION_ID)
                .ok()
                .filter(|id| all.iter().any(|s| &s.id == id)),
            (None, true) => None,
        };
        // The title is checked (and, when defaulted, de-duplicated) within
        // its group inside the insert transaction; a unique index backs it
        // up, so two concurrent adds can never end up with the same title
        // in one group.
        let (title, dedupe) = match &req.title {
            Some(t) => (validate_title(t)?, false),
            None => {
                let base = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .filter(|n| !n.is_empty())
                    .unwrap_or_else(|| "session".into());
                (
                    validate_title(&base).unwrap_or_else(|_| "session".into()),
                    true,
                )
            }
        };
        let s = Session {
            group,
            account,
            parent_id,
            ..created_row(title, path.to_string_lossy().into_owned(), tool)
        };
        let s = self.db.insert_session_titled(s, dedupe)?;
        log::info!(
            "added session {} ({}) tool={} path={}",
            s.short_id(),
            s.title,
            s.tool,
            s.path
        );
        Ok(s)
    }

    /// Fork session `id`: register a new Claude session (not started)
    /// whose first start runs `claude --resume <source conversation>
    /// --fork-session`, so its conversation begins as a copy of the
    /// source's and the two diverge from there. Same path and account as
    /// the source, its group unless `opts` says otherwise, no parent. The
    /// source is only read (it may be running, or archived). Refused for a
    /// session that cannot be forked ([`Session::fork_refusal`]).
    pub fn fork_session(&self, id: &str, opts: ForkOptions) -> Result<Session> {
        let src = self.get_session(id)?;
        if let Some(why) = src.fork_refusal() {
            return Err(Error::Invalid(why));
        }
        if let Some(a) = &src.account {
            if !self.config.accounts.contains_key(a) {
                return Err(Error::Invalid(format!(
                    "'{}' uses account '{a}', which is not configured (define [accounts.{a}] in \
                     config)",
                    src.title
                )));
            }
        }
        if !Path::new(&src.path).is_dir() {
            return Err(Error::Invalid(format!(
                "working directory {} of '{}' no longer exists",
                src.path, src.title
            )));
        }
        let group = match opts.group {
            None => src.group.clone(),
            Some(g) => g.as_deref().map(validate_group).transpose()?,
        };
        // Like `add`: an explicit title must be free in the group, the
        // default one is de-duplicated (`-fork-2`, ...) atomically.
        let (title, dedupe) = match &opts.title {
            Some(t) => (validate_title(t)?, false),
            None => (default_fork_title(&src.title), true),
        };
        let s = Session {
            group,
            account: src.account.clone(),
            fork_from: src.tool_session_id.clone(),
            ..created_row(title, src.path.clone(), Tool::Claude)
        };
        let s = self.db.insert_session_titled(s, dedupe)?;
        log::info!(
            "forked session {} ({}) as {} ({}) from conversation {}",
            src.short_id(),
            src.title,
            s.short_id(),
            s.title,
            s.fork_from.as_deref().unwrap_or("?")
        );
        Ok(s)
    }

    fn server_options(&self) -> ServerOptions {
        ServerOptions {
            history_limit: self.config.tmux.history_limit,
            detach_key: self.config.tmux.detach_key.clone(),
            load_user_config: self.config.tmux.load_user_config,
            home: util::home_dir(),
        }
    }

    /// Write `<data>/tmux.conf` if its contents changed; returns its path.
    pub fn write_tmux_conf(&self) -> Result<PathBuf> {
        let text = self.server_options().render();
        let p = self.paths.tmux_conf();
        if std::fs::read_to_string(&p).ok().as_deref() != Some(text.as_str()) {
            util::write_atomic(&p, text.as_bytes())
                .map_err(|e| Error::io(format!("writing {}", p.display()), e))?;
        }
        Ok(p)
    }

    /// A status pass without waking parents: records the end of every
    /// launch that ended (reaping dead panes) before an action looks at
    /// tmux. Fails when tmux cannot be asked. Returns the snapshot taken
    /// before reaping and whether dead panes were reaped (then the server
    /// may have exited with its last session: `exit-empty`).
    fn refresh(&self) -> Result<(crate::core::TmuxSnapshot, bool)> {
        let report = self.status_engine().pass()?;
        let reaped = report.reaped > 0;
        match (report.snapshot, report.tmux_error) {
            (Some(s), None) => Ok((s, reaped)),
            (_, e) => Err(Error::Invalid(format!(
                "tmux is not usable: {}",
                e.unwrap_or_else(|| "unknown error".into())
            ))),
        }
    }

    /// Refuse to resume a conversation whose transcript was written moments
    /// ago by someone other than this session's own last launch. Catches
    /// what the command-line scan cannot see: a process that ran `/clear`
    /// keeps its *old* conversation id in its argv while writing the new one
    /// (agent-deck after `/clear`). Best effort: a conversation open
    /// elsewhere but idle for a while is not detected.
    fn ensure_transcript_quiet(&self, s: &Session, conv: &str) -> Result<()> {
        let home = util::home_dir();
        let dir = s
            .account
            .as_deref()
            .and_then(|a| self.config.account_claude_dir(a, home.as_deref()))
            .or_else(|| {
                std::env::var_os("CLAUDE_CONFIG_DIR")
                    .filter(|v| !v.is_empty())
                    .map(PathBuf::from)
            })
            .or_else(|| home.map(|h| h.join(".claude")));
        let Some((path, mtime)) = dir.and_then(|d| newest_transcript(&d, conv)) else {
            return Ok(());
        };
        let now = now_ms();
        let ours_until = if s.launch_gen > 0 && !s.status.is_live() {
            s.status_updated_at.saturating_add(OWN_FLUSH_MS)
        } else {
            i64::MIN
        };
        if mtime > ours_until && now - mtime < TRANSCRIPT_RECENT_MS {
            return Err(Error::Invalid(format!(
                "Claude conversation {conv} of session '{}' was modified {} ago by another \
                 process ({}); it may be open elsewhere (agent-deck, also after /clear there). \
                 Close it there, then start again after {} s without changes: the same \
                 conversation must not run twice",
                s.title,
                util::format_duration_ms((now - mtime).max(0)),
                path.display(),
                TRANSCRIPT_RECENT_MS / 1000
            )));
        }
        Ok(())
    }

    /// How a server started now would be launched (`[tmux] launch_as`).
    pub fn server_launch_plan(&self) -> LaunchPlan {
        let unit = systemd::server_unit_name(self.tmux.socket_name());
        match self.config.tmux.launch_as {
            LaunchAs::Direct => LaunchPlan {
                mode: LaunchAs::Direct,
                unit: None,
                wrap: Vec::new(),
                note: Some(
                    "launch_as = \"direct\": the server inherits the cgroup of whatever starts it"
                        .into(),
                ),
                error: None,
            },
            want => match systemd::user_manager_available() {
                Ok(bin) => LaunchPlan {
                    mode: LaunchAs::Scope,
                    wrap: systemd::scope_wrapper(&bin, &unit),
                    unit: Some(unit),
                    note: None,
                    error: None,
                },
                Err(why) if want == LaunchAs::Auto => LaunchPlan {
                    mode: LaunchAs::Direct,
                    unit: None,
                    wrap: Vec::new(),
                    note: Some(format!("launch_as = \"auto\" falls back to direct: {why}")),
                    error: None,
                },
                Err(why) => LaunchPlan {
                    mode: LaunchAs::Scope,
                    unit: Some(unit),
                    wrap: Vec::new(),
                    note: None,
                    error: Some(format!(
                        "launch_as = \"scope\" but systemd-run --user is not usable: {why}"
                    )),
                },
            },
        }
    }

    /// `new-session`, starting the server in its own scope when it is not
    /// running (per [`Context::server_launch_plan`]). A systemd-run failure
    /// (unit name still taken by a dying server, user bus gone) is retried
    /// once with a unique unit name; in `auto` mode any failure of the
    /// wrapped start then falls back to a direct start (when no session was
    /// created).
    fn create_tmux_session(
        &self,
        spec: &NewSessionSpec<'_>,
        server_running: bool,
    ) -> Result<NewSessionInfo> {
        // A start directory or argument tmux would rewrite is passed safely by
        // `Tmux::new_session` (`#` doubled, a final `;` escaped).
        if server_running {
            return Ok(self.tmux.new_session(spec)?);
        }
        let plan = self.server_launch_plan();
        if let Some(e) = plan.error {
            return Err(Error::Invalid(e));
        }
        if plan.wrap.is_empty() {
            if let Some(n) = &plan.note {
                log::info!("starting tmux server directly ({n})");
            }
            return Ok(self.tmux.new_session(spec)?);
        }
        let first = self.tmux.new_session(&NewSessionSpec {
            wrap: &plan.wrap,
            ..spec.clone()
        });
        let mut err = match first {
            Ok(info) => {
                log::info!(
                    "started tmux server '{}' in {}",
                    self.tmux.socket_name(),
                    plan.unit.as_deref().unwrap_or("its own scope")
                );
                return Ok(info);
            }
            Err(e) => e,
        };
        if let TmuxError::Failed { stderr, .. } = &err {
            if systemd::is_systemd_run_failure(stderr) {
                log::warn!("systemd-run failed ({stderr}); retrying with a unique unit name");
                let unique = format!(
                    "{}-{}.scope",
                    plan.unit
                        .as_deref()
                        .unwrap_or("agent-swarm-tmux")
                        .trim_end_matches(".scope"),
                    now_ms()
                );
                let wrap2: Vec<String> = plan
                    .wrap
                    .iter()
                    .map(|w| {
                        if w.starts_with("--unit=") {
                            format!("--unit={unique}")
                        } else {
                            w.clone()
                        }
                    })
                    .collect();
                match self.tmux.new_session(&NewSessionSpec {
                    wrap: &wrap2,
                    ..spec.clone()
                }) {
                    Ok(info) => return Ok(info),
                    Err(e) => err = e,
                }
            }
        }
        // `auto`: whatever made the wrapped start fail (systemd-run refusing
        // a property an older systemd does not know, a bus error, ...), a
        // direct start is still possible, as long as nothing was created.
        let wrapper_failed = match &err {
            TmuxError::Failed { .. } => true,
            TmuxError::NotFound(p) => p != self.tmux.binary(),
            _ => false,
        };
        if self.config.tmux.launch_as == LaunchAs::Auto
            && wrapper_failed
            && matches!(self.tmux.has_session(spec.name), Ok(false))
        {
            log::warn!(
                "starting the tmux server under systemd-run failed ({err}); starting it directly"
            );
            return Ok(self.tmux.new_session(spec)?);
        }
        Err(err.into())
    }

    /// After tmux created the pane: remember which units the pane and the
    /// server run in, and (with `[tmux] protect_panes`) ask systemd-oomd to
    /// avoid the pane's scope. Never fails the start.
    fn after_launch(&self, s: &Session, launch_gen: i64, info: &NewSessionInfo) {
        let pane_pid = info.pane_pid;
        let pane_start = pane_pid.and_then(crate::core::procscan::process_start);
        let server_unit = info.server_pid.and_then(systemd::unit_of_pid);
        // tmux moves the pane into its own scope asynchronously; take it if
        // it is there already, otherwise the status pass fills it in.
        let pane_unit = |wait: Duration| -> Option<String> {
            let pid = info.pane_pid?;
            let deadline = Instant::now() + wait;
            loop {
                let u = systemd::unit_of_pid(pid);
                if u.is_some() && u != server_unit {
                    return u;
                }
                if Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        };
        let mut unit = pane_unit(Duration::ZERO);
        if self.config.tmux.protect_panes {
            if unit.is_none() {
                unit = pane_unit(Duration::from_secs(3));
            }
            match unit.as_deref() {
                Some(u) => match systemd::protect_unit(u) {
                    Ok(()) => {
                        log::info!("session {}: asked systemd-oomd to avoid {u}", s.short_id())
                    }
                    Err(e) => log::warn!("session {}: protect_panes: {e}", s.short_id()),
                },
                None => log::warn!(
                    "session {}: protect_panes: the pane never got a scope of its own",
                    s.short_id()
                ),
            }
        }
        if let Err(e) = self.db.set_launch_info(
            &s.id,
            launch_gen,
            &crate::core::db::LaunchInfo {
                server_start: info.server_start,
                server_unit: server_unit.as_deref(),
                unit: unit.as_deref(),
                pane_id: Some(info.pane_id.as_str()),
                pane_pid: pane_pid.map(i64::from),
                pane_start,
            },
        ) {
            log::warn!("session {}: recording launch facts: {e}", s.short_id());
        }
    }

    /// Start a stopped session. Claude sessions resume their conversation
    /// when one exists. Errors with [`Error::AlreadyRunning`] if live.
    pub fn start_session(&self, id: &str) -> Result<Session> {
        let s = self.get_session(id)?;
        if s.archived_at.is_some() {
            return Err(Error::Invalid(format!(
                "session '{}' is archived; unarchive it first (agent-swarm session unarchive {})",
                s.title,
                s.short_id()
            )));
        }
        // Records how the previous launch ended (and reaps its dead pane)
        // before anything is relaunched.
        let (snap, mut killed) = self.refresh()?;
        let s = self.get_session(id)?;
        if snap.pane_live(&s.tmux_session) {
            return Err(Error::AlreadyRunning(s.title.clone()));
        }
        if snap.get(&s.tmux_session).is_some() {
            // A dead pane whose end was recorded earlier: clear it.
            killed |= self.tmux.kill_session(&s.tmux_session)?;
        }
        // Killing the server's last session ends the server: ask again, so
        // a new server is started the configured way (its own scope).
        let server_running = if killed && snap.server_running {
            self.tmux.server_running()?
        } else {
            snap.server_running
        };
        if !Path::new(&s.path).is_dir() {
            let msg = format!("working directory {} no longer exists", s.path);
            self.db.set_status(
                &s.id,
                Status::Error,
                StatusSource::System,
                Some(&msg),
                now_ms(),
            )?;
            return Err(Error::Invalid(msg));
        }
        let mode = if s.tool == Tool::Claude && s.fork_from.is_some() {
            // Until a fork has learned its own conversation id, every start
            // forks again: never a plain resume of the source's. Its source
            // may be running: forking only reads that transcript, so the
            // guards below (for the conversation a start opens) do not
            // apply to it.
            LaunchMode::Fork
        } else if s.tool == Tool::Claude && s.tool_session_id.is_some() && s.tool_resumable {
            LaunchMode::Resume
        } else {
            LaunchMode::Fresh
        };
        if mode == LaunchMode::Resume {
            if let Some(conv) = &s.tool_session_id {
                ensure_conversation_free(&s, conv)?;
                self.ensure_transcript_quiet(&s, conv)?;
            }
        }
        let parent = match &s.parent_id {
            Some(pid) => self.db.get_session(pid)?,
            None => None,
        };
        let identity_text = identity::render(&s, parent.as_ref(), &self.exe);
        let fresh_id = uuid::Uuid::new_v4().to_string();
        let socket = self.tmux.socket_name().to_string();
        let home = util::home_dir();
        let passthrough = launch::passthrough_env();
        let launch_gen = s.launch_gen + 1;
        let spec = launch::build(&LaunchInputs {
            session: &s,
            config: &self.config,
            paths: &self.paths,
            exe: &self.exe,
            socket: &socket,
            home: home.as_deref(),
            mode,
            launch_gen,
            fresh_tool_session_id: &fresh_id,
            identity: &identity_text,
            passthrough_env: &passthrough,
        })?;
        let now = now_ms();
        let detail = match spec.mode {
            LaunchMode::Fresh => "launching",
            LaunchMode::Resume => "resuming",
            LaunchMode::Fork => "forking",
        };
        // DB first: a hook from a fast-starting tool must land *after* this.
        // A compare-and-set on the generation: of two concurrent starts of
        // this session exactly one gets past here.
        if !self.db.mark_starting(
            &s.id,
            spec.tool_session_id
                .as_deref()
                .or(s.tool_session_id.as_deref()),
            spec.mode == LaunchMode::Resume,
            launch_gen,
            Some(detail),
            now,
        )? {
            return Err(Error::Invalid(format!(
                "session '{}' is being started by another process (its current launch has not \
                 ended)",
                s.title
            )));
        }
        let before = self.server_options().runtime_commands();
        let after = if s.tool == Tool::Shell {
            vec![shell_marker(&s.tmux_session)]
        } else {
            Vec::new()
        };
        let res = self.write_launch_files(&s.id, &spec).and_then(|conf| {
            self.create_tmux_session(
                &NewSessionSpec {
                    name: &s.tmux_session,
                    cwd: &spec.cwd,
                    env: &spec.env,
                    argv: &spec.argv,
                    width: self.config.tmux.width,
                    height: self.config.tmux.height,
                    server_conf: Some(&conf),
                    wrap: &[],
                    before: &before,
                    after: &after,
                },
                server_running,
            )
        });
        let info = match res {
            Ok(info) => info,
            Err(Error::Tmux(TmuxError::DuplicateSession(_))) => {
                // Its tmux session exists after all (created by a start this
                // process could not see): running, not a failed launch.
                return Err(Error::AlreadyRunning(s.title.clone()));
            }
            Err(e) => {
                log::error!("session {} ({}): launch failed: {e}", s.short_id(), s.title);
                let now = now_ms();
                let verdict = death::classify(
                    &death::PaneEnd::LaunchFailed {
                        error: e.to_string(),
                    },
                    &death::LaunchFacts {
                        started_at: Some(now),
                        ..death::LaunchFacts::default()
                    },
                    None,
                    now,
                );
                self.db.record_death(
                    &NewDeath {
                        session_id: &s.id,
                        launch_gen,
                        verdict: &verdict,
                        started_at: Some(now),
                        detected_at: now,
                        tail: None,
                        unit: None,
                        server_unit: None,
                        set_status: true,
                    },
                    None,
                )?;
                return Err(e);
            }
        };
        self.after_launch(&s, launch_gen, &info);
        log::info!(
            "started session {} ({}) mode={:?} argv={:?}",
            s.short_id(),
            s.title,
            spec.mode,
            spec.argv
        );
        self.get_session(id)
    }

    /// Replace the runtime files of the previous launch with `spec`'s and
    /// write the tmux config; returns the config's path.
    fn write_launch_files(&self, id: &str, spec: &launch::LaunchSpec) -> Result<PathBuf> {
        self.clear_runtime_files(id);
        for (path, contents) in &spec.files {
            util::write_atomic(path, contents.as_bytes())
                .map_err(|e| Error::io(format!("writing {}", path.display()), e))?;
        }
        self.write_tmux_conf()
    }

    /// Remove generated files of previous launches (best effort).
    fn clear_runtime_files(&self, id: &str) {
        let dir = self.paths.session_runtime_dir(id);
        let Ok(rd) = std::fs::read_dir(&dir) else {
            return;
        };
        for e in rd.flatten() {
            let name = e.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("claude-settings") && name.ends_with(".json") {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }

    /// Stop a session (kills its tmux session). It is no longer meant to be
    /// running (`recover` leaves it alone). Idempotent.
    pub fn stop_session(&self, id: &str) -> Result<Session> {
        self.get_session(id)?;
        // A launch that already ended keeps its own death record.
        let snap = match self.refresh() {
            Ok((snap, _)) => Some(snap),
            Err(e) => {
                log::warn!("stop: status pass failed: {e}");
                None
            }
        };
        let s = self.get_session(id)?;
        let in_tmux = snap
            .as_ref()
            .is_none_or(|sn| sn.get(&s.tmux_session).is_some());
        // The database first: a status pass running between the kill and this
        // write would otherwise record the kill as a death.
        if in_tmux || s.status.is_live() || s.launch_open() || s.desired_running {
            self.db
                .mark_stopped_by_user(&s.id, "stopped by user", now_ms())?;
            log::info!("stopped session {} ({})", s.short_id(), s.title);
        }
        self.tmux.kill_session(&s.tmux_session)?;
        self.get_session(id)
    }

    /// Stop (if running) and start again; claude resumes its conversation.
    /// Not a death: the launch is closed (and stays meant to be running)
    /// before its tmux session is killed.
    pub fn restart_session(&self, id: &str) -> Result<Session> {
        self.get_session(id)?;
        // Record a launch that already ended before its pane is killed.
        let (snap, _) = self.refresh()?;
        let s = self.get_session(id)?;
        if snap.get(&s.tmux_session).is_some() || s.status.is_live() || s.launch_open() {
            self.db.close_launch(&s.id, "restarting", now_ms())?;
        }
        self.tmux.kill_session(&s.tmux_session)?;
        self.db.add_event(Some(&s.id), "restart", None, now_ms())?;
        self.start_session(id)
    }

    /// Remove a session: kill tmux, delete its runtime files and its row.
    /// A live session requires `force`.
    pub fn remove_session(&self, id: &str, force: bool) -> Result<()> {
        let s = self.get_session(id)?;
        if !force && self.is_running(&s)? {
            return Err(Error::Invalid(format!(
                "session '{}' is running; stop it first or pass --force",
                s.title
            )));
        }
        self.tmux.kill_session(&s.tmux_session)?;
        let dir = self.paths.session_runtime_dir(&s.id);
        if dir.exists() {
            std::fs::remove_dir_all(&dir)
                .map_err(|e| Error::io(format!("removing {}", dir.display()), e))?;
        }
        self.db.delete_session(&s.id, now_ms())?;
        log::info!("removed session {} ({})", s.short_id(), s.title);
        Ok(())
    }

    /// Rename / regroup / (un)archive. A title another session of the same
    /// group uses is an "already exists" error, also when moving into a
    /// group (checked atomically by the database).
    pub fn update_session(&self, id: &str, u: SessionUpdate) -> Result<Session> {
        let s = self.get_session(id)?;
        if let Some(t) = u.title {
            let t = validate_title(&t)?;
            if t != s.title {
                self.db.rename_session(&s.id, &t)?;
            }
        }
        if let Some(g) = u.group {
            let g = g.as_deref().map(validate_group).transpose()?;
            self.db.set_session_group(&s.id, g.as_deref(), now_ms())?;
        }
        if let Some(a) = u.archived {
            self.db.set_archived(&s.id, a.then(now_ms))?;
        }
        self.get_session(id)
    }

    /// Archive a session: hidden from default `list`/`status` output and
    /// skipped by status passes. A live session is refused unless `stop`,
    /// which stops it first. Archived sessions cannot be started until
    /// unarchived. Idempotent.
    pub fn archive_session(&self, id: &str, stop: bool) -> Result<Session> {
        let s = self.get_session(id)?;
        if s.archived_at.is_some() {
            return Ok(s);
        }
        // Status passes skip archived sessions: record how the current
        // launch ended (and reap its dead pane) now, or never.
        let (snap, _) = self.refresh()?;
        let s = self.get_session(id)?;
        if snap.pane_live(&s.tmux_session) {
            if !stop {
                return Err(Error::Invalid(format!(
                    "session '{}' is running; stop it first or pass --stop",
                    s.title
                )));
            }
            self.stop_session(&s.id)?;
        }
        let now = now_ms();
        self.db.set_archived(&s.id, Some(now))?;
        self.db.add_event(Some(&s.id), "archived", None, now)?;
        log::info!("archived session {} ({})", s.short_id(), s.title);
        self.get_session(id)
    }

    /// Undo [`Context::archive_session`]. Idempotent.
    pub fn unarchive_session(&self, id: &str) -> Result<Session> {
        let s = self.get_session(id)?;
        if s.archived_at.is_some() {
            self.db.set_archived(&s.id, None)?;
            self.db
                .add_event(Some(&s.id), "unarchived", None, now_ms())?;
            log::info!("unarchived session {} ({})", s.short_id(), s.title);
        }
        self.get_session(id)
    }

    pub fn rename_session(&self, id: &str, title: &str) -> Result<Session> {
        self.update_session(
            id,
            SessionUpdate {
                title: Some(title.to_string()),
                ..SessionUpdate::default()
            },
        )
    }

    pub fn move_session(&self, id: &str, group: Option<&str>) -> Result<Session> {
        self.update_session(
            id,
            SessionUpdate {
                group: Some(group.map(str::to_string)),
                ..SessionUpdate::default()
            },
        )
    }

    // ----- interaction ----------------------------------------------------

    /// Type `text` into the session (paste + Enter when `enter`): into the
    /// pane the session was launched in, never into another pane the user
    /// split off (which may be a shell).
    pub fn send_text(&self, id: &str, text: &str, enter: bool) -> Result<()> {
        let s = self.get_session(id)?;
        let target = match self
            .tmux
            .typing_target(&s.tmux_session, s.launch_pane_id.as_deref())?
        {
            TypingTarget::Pane { id, .. } => id,
            TypingTarget::Gone => return Err(Error::NotRunning(s.title)),
            TypingTarget::Ambiguous => {
                return Err(Error::Invalid(format!(
                    "session '{}' has several panes and the pane it was launched in is not \
                     known (it was started by an older agent-swarm); restart it or close the \
                     other panes",
                    s.title
                )));
            }
        };
        self.tmux.send_text_to(
            &target,
            &s.tmux_session,
            text,
            enter,
            Duration::from_millis(self.config.tmux.send_enter_delay_ms),
        )?;
        self.db.add_event(
            Some(&s.id),
            "send",
            Some(&util::truncate(text.lines().next().unwrap_or(""), 120)),
            now_ms(),
        )?;
        Ok(())
    }

    /// `session send` between sessions: like [`Context::send_text`], but
    /// when this process runs inside another agent-swarm session
    /// (`$AGENT_SWARM_SESSION_ID` names an existing session other than the
    /// target), the text is prefixed with `[agent-swarm from:<sender id>] `
    /// so the receiving agent knows who wrote it. Shell targets never get
    /// the prefix (it would run as part of the command). Returns the sender
    /// id when the prefix was added.
    pub fn send_message(&self, id: &str, text: &str, enter: bool) -> Result<Option<String>> {
        let target = self.get_session(id)?;
        let sender = std::env::var(launch::ENV_SESSION_ID)
            .ok()
            .filter(|v| !v.is_empty())
            .map(|v| self.db.get_session(&v))
            .transpose()?
            .flatten();
        let (text, from) = prefixed_message(sender.as_ref(), &target, text);
        self.send_text(&target.id, &text, enter)?;
        Ok(from)
    }

    /// Last `lines` lines of a tmux session's active pane, by tmux session
    /// name. A missing session or server is [`Error::NotRunning`].
    pub fn capture_tmux(&self, tmux_name: &str, lines: usize, escapes: bool) -> Result<String> {
        capture_tmux(&self.tmux, tmux_name, lines, escapes)
    }

    /// Last `lines` lines of the session's pane. When the session is not
    /// running, the last lines recorded when its last launch ended (up to
    /// [`death::TAIL_LINES`]); [`Error::NotRunning`] if there are none.
    pub fn capture_output(&self, id: &str, lines: usize, escapes: bool) -> Result<String> {
        let s = self.get_session(id)?;
        match capture_tmux(&self.tmux, &s.tmux_session, lines, escapes) {
            Err(Error::NotRunning(_)) => match self.last_tail(&s.id)? {
                Some(t) => {
                    let all: Vec<&str> = t.lines().collect();
                    Ok(all[all.len().saturating_sub(lines)..].join("\n"))
                }
                None => Err(Error::NotRunning(s.title)),
            },
            other => other,
        }
    }

    /// The pane output recorded with the session's newest death record.
    pub fn last_tail(&self, id: &str) -> Result<Option<String>> {
        Ok(self
            .db
            .deaths_for(id, 1)?
            .into_iter()
            .next()
            .and_then(|d| d.tail)
            .filter(|t| !t.trim().is_empty()))
    }

    /// Death records of a session, newest first.
    pub fn deaths(&self, id: &str, limit: usize) -> Result<Vec<DeathRecord>> {
        self.db.deaths_for(id, limit)
    }

    /// Persist a group's collapsed flag (TUI). Unknown groups are ignored.
    pub fn set_group_collapsed(&self, name: &str, collapsed: bool) -> Result<bool> {
        self.db.set_group_collapsed(name, collapsed)
    }

    /// Attach the terminal to a running session (blocks until detach), then
    /// acknowledge a finished turn.
    pub fn attach(&self, id: &str) -> Result<()> {
        let s = self.get_session(id)?;
        if !self.is_running(&s)? {
            return Err(Error::NotRunning(s.title));
        }
        self.tmux.attach(&s.tmux_session)?;
        self.acknowledge(&s.id)?;
        Ok(())
    }

    /// Mark a finished, unseen turn (`waiting` + turn-complete) as seen
    /// (`idle`). Permission prompts are not cleared. Returns true if changed.
    pub fn acknowledge(&self, id: &str) -> Result<bool> {
        let now = now_ms();
        self.db.write(|tx| {
            let n = tx.execute(
                "UPDATE sessions SET status = 'idle', status_source = 'user', status_detail = 'acknowledged', \
                 status_updated_at = ?2, status_rev = status_rev + 1 \
                 WHERE id = ?1 AND status = 'waiting' AND status_detail = ?3",
                rusqlite::params![id, now, DETAIL_TURN_COMPLETE],
            )?;
            if n > 0 {
                crate::core::db::insert_event_tx(tx, Some(id), "status:idle", Some("acknowledged"), now)?;
            }
            Ok(n > 0)
        })
    }

    /// Wait until a just-started session can take input. Shell and custom
    /// sessions are ready immediately; claude sessions once any hook arrived.
    /// Fails if the session stops or errors meanwhile.
    pub fn wait_until_ready(&self, id: &str, timeout: Duration) -> Result<Session> {
        let deadline = Instant::now() + timeout;
        loop {
            let s = self.get_session(id)?;
            match s.status {
                Status::Stopped | Status::Error => {
                    return Err(Error::Invalid(format!(
                        "session '{}' is {}{}",
                        s.title,
                        s.status,
                        s.status_detail
                            .as_deref()
                            .map(|d| format!(" ({d})"))
                            .unwrap_or_default()
                    )));
                }
                _ if s.tool != Tool::Claude => return Ok(s),
                _ if s.status_source == StatusSource::Hook => return Ok(s),
                _ => {}
            }
            if Instant::now() >= deadline {
                return Err(Error::Invalid(format!(
                    "session '{}' did not report ready within {}s (no Claude hook events; is the workspace trust dialog open?)",
                    s.title,
                    timeout.as_secs()
                )));
            }
            // A pane that died during startup should be noticed quickly.
            let snap = self.tmux.list_panes()?;
            match snap.get(&s.tmux_session) {
                Some(p) if p.dead => {
                    self.status_pass()?;
                }
                None if now_ms() - s.status_updated_at > 1_000 => {
                    self.status_pass()?;
                }
                _ => {}
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// add + start + (optionally) wait for readiness and send a message.
    /// A failed add is an error; a failed start after it is not (the
    /// session exists): it is [`LaunchOutcome::start_error`].
    pub fn launch_session(
        &self,
        req: NewSession,
        message: Option<&str>,
        wait: Duration,
    ) -> Result<LaunchOutcome> {
        let s = self.add_session(req)?;
        let s = match self.start_session(&s.id) {
            Ok(s) => s,
            Err(e) => {
                return Ok(LaunchOutcome {
                    session: self.get_session(&s.id).unwrap_or(s),
                    message_sent: false,
                    note: None,
                    start_error: Some(e.to_string()),
                });
            }
        };
        let Some(msg) = message.filter(|m| !m.trim().is_empty()) else {
            return Ok(LaunchOutcome {
                session: s,
                message_sent: false,
                note: None,
                start_error: None,
            });
        };
        match self.wait_until_ready(&s.id, wait) {
            Ok(_) => {
                self.send_text(&s.id, msg, true)?;
                Ok(LaunchOutcome {
                    session: self.get_session(&s.id)?,
                    message_sent: true,
                    note: None,
                    start_error: None,
                })
            }
            Err(e) => Ok(LaunchOutcome {
                session: self.get_session(&s.id)?,
                message_sent: false,
                note: Some(format!("message not sent: {e}")),
                start_error: None,
            }),
        }
    }

    // ----- groups ---------------------------------------------------------

    pub fn list_groups(&self) -> Result<Vec<Group>> {
        self.db.list_groups()
    }

    pub fn add_group(&self, name: &str) -> Result<()> {
        let n = validate_group(name)?;
        self.db.ensure_group(&n, now_ms())
    }

    /// Delete a group; its sessions become ungrouped. The name is trimmed
    /// like [`Context::add_group`] trims it. Refused when one of its titles
    /// is already used by an ungrouped session.
    pub fn remove_group(&self, name: &str) -> Result<()> {
        let n = normalize_group(name);
        if self.db.delete_group(n)? {
            Ok(())
        } else {
            Err(Error::GroupNotFound(n.to_string()))
        }
    }

    /// Rename a group; its sessions follow. `from = None` names the
    /// ungrouped sessions: they all (archived ones too) move into the new
    /// group `to`. `from` is trimmed like [`Context::remove_group`] trims
    /// it, `to` is validated like [`Context::add_group`] validates it.
    /// Refused when `to` exists. Running sessions keep the old name in
    /// their `identity.md` until their next start (as a session rename
    /// does).
    pub fn rename_group(&self, from: Option<&str>, to: &str) -> Result<String> {
        let from = from.map(normalize_group);
        let to = validate_group(to)?;
        if self.db.rename_group(from, &to, now_ms())? {
            match from {
                Some(f) if f == to => {}
                Some(f) => log::info!("renamed group {f} to {to}"),
                None => log::info!("moved the ungrouped sessions to group {to}"),
            }
            Ok(to)
        } else {
            match from {
                Some(f) => Err(Error::GroupNotFound(f.to_string())),
                None => Err(Error::Invalid("there are no ungrouped sessions".into())),
            }
        }
    }

    // ----- inbox ----------------------------------------------------------

    pub fn drain_inbox(&self, id: &str) -> Result<Vec<InboxItem>> {
        self.db.drain_inbox(id)
    }

    pub fn peek_inbox(&self, id: &str) -> Result<Vec<InboxItem>> {
        self.db.peek_inbox(id)
    }

    /// Short human description of a session for messages.
    pub fn describe(s: &Session) -> String {
        format!("{} ({})", s.title, short_id(&s.id))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::core::config::Config;
    use crate::core::db::tests::sample;
    use crate::core::paths::Paths;

    /// A context in a temp dir with a unique tmux socket. Tests using it
    /// must not start sessions (no tmux server is created).
    pub(crate) fn test_ctx() -> (tempfile::TempDir, Context) {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::under(dir.path());
        let mut config = Config::default();
        config.tmux.socket_name = format!("agent-swarm-unit-{}", std::process::id());
        config.tmux.load_user_config = false;
        config.default_tool = "shell".into();
        let socket = config.tmux.socket_name.clone();
        let mut ctx = Context::from_parts(paths, config).unwrap();
        // from_parts honours $AGENT_SWARM_SOCKET (set inside every session):
        // a test must never talk to a real server.
        ctx.tmux = Tmux::new("tmux", &socket, ctx.tmux.timeout());
        (dir, ctx)
    }

    fn add(ctx: &Context, dir: &Path, title: Option<&str>) -> Session {
        ctx.add_session(NewSession {
            path: dir.to_path_buf(),
            title: title.map(str::to_string),
            no_parent: true,
            ..NewSession::default()
        })
        .unwrap()
    }

    #[test]
    fn resolve_rules() {
        let mut a = sample("aaaa1111-0000-4000-8000-000000000000", "alpha");
        a.tmux_session = "as-aaaa1111".into();
        let b = sample("aaaa2222-0000-4000-8000-000000000000", "beta");
        let c = sample("cccc0000-0000-4000-8000-000000000000", "Alpha");
        let all = vec![a.clone(), b.clone(), c.clone()];
        assert_eq!(resolve_in(&all, &a.id).unwrap().id, a.id);
        assert_eq!(resolve_in(&all, "as-aaaa1111").unwrap().id, a.id);
        assert_eq!(resolve_in(&all, "alpha").unwrap().id, a.id); // exact title beats ci
        assert_eq!(resolve_in(&all, "Alpha").unwrap().id, c.id);
        assert_eq!(resolve_in(&all, "aaaa2").unwrap().id, b.id);
        assert_eq!(resolve_in(&all, "cccc").unwrap().id, c.id);
        assert_eq!(resolve_in(&all, "BETA").unwrap().id, b.id);
        match resolve_in(&all, "aaaa") {
            Err(Error::Ambiguous { candidates, .. }) => assert_eq!(candidates.len(), 2),
            other => panic!("expected ambiguity, got {other:?}"),
        }
        let msg = resolve_in(&all, "aaaa").unwrap_err().to_string();
        assert!(msg.contains("alpha") && msg.contains("beta"), "{msg}");
        assert!(matches!(
            resolve_in(&all, "zzz"),
            Err(Error::SessionNotFound(_))
        ));
        assert!(matches!(
            resolve_in(&all, "  "),
            Err(Error::SessionNotFound(_))
        ));
        // review finding 14: an id prefix needs 4 characters
        assert!(matches!(
            resolve_in(&all, "c"),
            Err(Error::SessionNotFound(_))
        ));
        assert!(matches!(
            resolve_in(&all, "ccc"),
            Err(Error::SessionNotFound(_))
        ));
        let mut short = sample("3fff0000-0000-4000-8000-000000000000", "three");
        short.tmux_session = "as-3fff".into();
        let mut named = sample("4444aaaa-0000-4000-8000-000000000000", "3");
        named.tmux_session = "as-4444".into();
        let both = vec![short, named];
        assert_eq!(resolve_in(&both, "3").unwrap().title, "3");
        assert_eq!(resolve_in(&both, "3fff").unwrap().title, "three");
        // duplicate titles are ambiguous
        let d = sample("dddd0000-0000-4000-8000-000000000000", "beta");
        let all = vec![a, b, c, d];
        assert!(matches!(
            resolve_in(&all, "beta"),
            Err(Error::Ambiguous { .. })
        ));
    }

    fn grouped(id: &str, title: &str, group: Option<&str>) -> Session {
        let mut s = sample(id, title);
        s.group = group.map(str::to_string);
        s.tmux_session = tmux_name_for(id);
        s
    }

    #[test]
    fn resolve_by_group_and_title() {
        let w = grouped(
            "aaaa0001-0000-4000-8000-000000000000",
            "shell",
            Some("work"),
        );
        let p = grouped(
            "bbbb0002-0000-4000-8000-000000000000",
            "shell",
            Some("play"),
        );
        let u = grouped("cccc0003-0000-4000-8000-000000000000", "shell", None);
        let d = grouped("dddd0004-0000-4000-8000-000000000000", "docs", Some("play"));
        let all = vec![w.clone(), p.clone(), u.clone(), d.clone()];
        let id = |q: &str| resolve_in(&all, q).map(|s| s.id);
        // a bare title resolves when exactly one session has it
        assert_eq!(id("docs").unwrap(), d.id);
        assert_eq!(id("DOCS").unwrap(), d.id);
        // group/title, and /title for the ungrouped one
        assert_eq!(id("work/shell").unwrap(), w.id);
        assert_eq!(id("play/shell").unwrap(), p.id);
        assert_eq!(id("/shell").unwrap(), u.id);
        assert_eq!(id(" play/docs ").unwrap(), d.id);
        // case-insensitive like a bare title
        assert_eq!(id("WORK/Shell").unwrap(), w.id);
        assert!(matches!(id("work/docs"), Err(Error::SessionNotFound(_))));
        assert!(matches!(
            id("nowhere/shell"),
            Err(Error::SessionNotFound(_))
        ));
        // an ambiguous bare title lists group/title and short ids
        let err = resolve_in(&all, "shell").unwrap_err();
        match &err {
            Error::Ambiguous { candidates, .. } => {
                let names: Vec<&str> = candidates.iter().map(|(_, t)| t.as_str()).collect();
                assert_eq!(names, vec!["work/shell", "play/shell", "/shell"]);
            }
            other => panic!("expected ambiguity, got {other:?}"),
        }
        assert_eq!(
            err.to_string(),
            "'shell' is ambiguous; candidates:\n  aaaa0001  work/shell\n  bbbb0002  play/shell\n  \
             cccc0003  /shell"
        );
        assert!(matches!(id("SHELL"), Err(Error::Ambiguous { .. })));
        // ids, prefixes and tmux names still work as before
        assert_eq!(id(&w.id).unwrap(), w.id);
        assert_eq!(id("bbbb").unwrap(), p.id);
        assert_eq!(id(&u.tmux_session).unwrap(), u.id);
    }

    #[test]
    fn resolve_titles_and_groups_containing_slashes() {
        // group "a/b" + title "c", group "a" + title "b/c", ungrouped "a/b/c"
        let x = grouped("aaaa0001-0000-4000-8000-000000000000", "c", Some("a/b"));
        let y = grouped("bbbb0002-0000-4000-8000-000000000000", "b/c", Some("a"));
        let z = grouped("cccc0003-0000-4000-8000-000000000000", "a/b/c", None);
        let all = vec![x.clone(), y.clone(), z.clone()];
        let id = |q: &str| resolve_in(&all, q).map(|s| s.id);
        // every reading of "a/b/c" matches one session: ambiguous
        match resolve_in(&all, "a/b/c") {
            Err(Error::Ambiguous { candidates, .. }) => assert_eq!(candidates.len(), 3),
            other => panic!("expected ambiguity, got {other:?}"),
        }
        // the bare title "b/c" is y's title only; "c" is x's only
        assert_eq!(id("b/c").unwrap(), y.id);
        assert_eq!(id("c").unwrap(), x.id);
        // a leading slash means ungrouped
        assert_eq!(id("/a/b/c").unwrap(), z.id);
        // alone, each reading resolves
        assert_eq!(
            resolve_in(std::slice::from_ref(&x), "a/b/c").unwrap().id,
            x.id
        );
        assert_eq!(
            resolve_in(std::slice::from_ref(&y), "a/b/c").unwrap().id,
            y.id
        );
        assert_eq!(
            resolve_in(std::slice::from_ref(&z), "a/b/c").unwrap().id,
            z.id
        );
    }

    /// Review X7: an argument in the form of a complete session id names
    /// a session by its id (or tmux name) only. A session deleted since
    /// the caller looked is "not found", never another session whose
    /// title happens to be that id string.
    #[test]
    fn a_complete_id_never_matches_a_title() {
        let gone = "0a1b2c3d-1111-4222-8333-444455556666";
        let other = grouped("beef0001-0000-4000-8000-000000000000", gone, Some("g"));
        let all = vec![other.clone()];
        assert!(
            matches!(resolve_in(&all, gone), Err(Error::SessionNotFound(_))),
            "{:?}",
            resolve_in(&all, gone)
        );
        // not by a title in another letter case either
        let upper = gone.to_ascii_uppercase();
        assert!(
            matches!(resolve_in(&all, &upper), Err(Error::SessionNotFound(_))),
            "{:?}",
            resolve_in(&all, &upper)
        );
        // (with spaces around: the same)
        assert!(matches!(
            resolve_in(&all, &format!(" {gone} ")),
            Err(Error::SessionNotFound(_))
        ));
        // that session stays reachable by its own id and by group/title
        assert_eq!(resolve_in(&all, &other.id).unwrap().id, other.id);
        assert_eq!(resolve_in(&all, &format!("g/{gone}")).unwrap().id, other.id);
        // an existing id, in upper case: still that session (and never the
        // one whose title is that id in lower case)
        let real = grouped(gone, "real", None);
        let both = vec![other.clone(), real.clone()];
        assert_eq!(resolve_in(&both, gone).unwrap().id, real.id);
        assert_eq!(resolve_in(&both, &upper).unwrap().id, real.id);
        assert_eq!(
            resolve_in(&both, &other.id.to_ascii_uppercase())
                .unwrap()
                .id,
            other.id
        );
        // a title that only looks like an id in part is still a title
        let partial = grouped(
            "cccc0002-0000-4000-8000-000000000000",
            "0a1b2c3d-1111",
            None,
        );
        let all = vec![partial.clone()];
        assert_eq!(resolve_in(&all, "0a1b2c3d-1111").unwrap().id, partial.id);
    }

    /// A complete id also names a session whose tmux name is that id (one
    /// imported with its tmux session), exactly as written; a uuid that is
    /// one character short or long is not an id and goes the title way.
    #[test]
    fn a_complete_id_matches_a_tmux_name_but_a_near_id_is_a_title() {
        let id = "0a1b2c3d-1111-4222-8333-444455556666";
        let mut imported = grouped("beef0001-0000-4000-8000-000000000000", "t", None);
        imported.tmux_session = id.into();
        let all = vec![imported.clone()];
        assert_eq!(resolve_in(&all, id).unwrap().id, imported.id);
        // the tmux name is compared as written: not in another case
        assert!(matches!(
            resolve_in(&all, &id.to_ascii_uppercase()),
            Err(Error::SessionNotFound(_))
        ));
        let short = &id[..35];
        let long = format!("{id}7");
        let titled = vec![
            grouped("cccc0002-0000-4000-8000-000000000000", short, None),
            grouped("dddd0003-0000-4000-8000-000000000000", &long, None),
        ];
        assert_eq!(resolve_in(&titled, short).unwrap().title, short);
        assert_eq!(resolve_in(&titled, &long).unwrap().title, long);
        // a hyphen out of place: not an id either
        let odd = "0a1b2c3d1-111-4222-8333-444455556666";
        let titled = vec![grouped("eeee0004-0000-4000-8000-000000000000", odd, None)];
        assert_eq!(resolve_in(&titled, odd).unwrap().title, odd);
    }

    #[test]
    fn an_id_prefix_still_beats_a_case_insensitive_title() {
        // as before: exact title, then id prefix, then case-insensitive
        let a = grouped("beef0001-0000-4000-8000-000000000000", "x", Some("g"));
        let b = grouped("cccc0002-0000-4000-8000-000000000000", "BEEF", Some("g"));
        let c = grouped("dddd0003-0000-4000-8000-000000000000", "beef", Some("h"));
        let all = vec![a.clone(), b.clone(), c.clone()];
        assert_eq!(resolve_in(&all, "beef").unwrap().id, c.id, "exact title");
        assert_eq!(resolve_in(&all, "Beef").unwrap().id, a.id, "id prefix");
        assert_eq!(resolve_in(&all, "g/BEEF").unwrap().id, b.id);
        assert_eq!(resolve_in(&all, "h/beef").unwrap().id, c.id);
    }

    #[test]
    fn same_title_in_two_groups_through_the_context() {
        let (dir, ctx) = test_ctx();
        let new = |title: &str, group: Option<&str>| {
            ctx.add_session(NewSession {
                path: dir.path().to_path_buf(),
                title: Some(title.into()),
                group: group.map(str::to_string),
                no_parent: true,
                ..NewSession::default()
            })
        };
        let a = new("shell", Some("a")).unwrap();
        let b = new("shell", Some("b")).unwrap();
        let u = new("shell", None).unwrap();
        assert_ne!(a.tmux_session, b.tmux_session);
        assert_ne!(a.tmux_session, u.tmux_session);
        let e = new("shell", Some("a")).unwrap_err().to_string();
        assert_eq!(e, "a session titled 'shell' already exists in group 'a'");
        let e = new("shell", None).unwrap_err().to_string();
        assert!(e.contains("among the ungrouped sessions"), "{e}");
        // a parent named by group/title
        let kid = ctx
            .add_session(NewSession {
                path: dir.path().to_path_buf(),
                title: Some("kid".into()),
                parent: Some("b/shell".into()),
                ..NewSession::default()
            })
            .unwrap();
        assert_eq!(kid.parent_id.as_deref(), Some(b.id.as_str()));
        let e = ctx
            .add_session(NewSession {
                path: dir.path().to_path_buf(),
                parent: Some("shell".into()),
                ..NewSession::default()
            })
            .unwrap_err();
        assert!(matches!(e, Error::Ambiguous { .. }), "{e}");
        // defaulted titles are de-duplicated within the group only
        let work = dir.path().join("proj");
        std::fs::create_dir(&work).unwrap();
        let mut titles = Vec::new();
        for g in [Some("a"), Some("b"), Some("a")] {
            let s = ctx
                .add_session(NewSession {
                    path: work.clone(),
                    group: g.map(str::to_string),
                    no_parent: true,
                    ..NewSession::default()
                })
                .unwrap();
            titles.push(s.title);
        }
        assert_eq!(titles, vec!["proj", "proj", "proj-2"]);
        // rename and move are checked against the session's (target) group
        let e = ctx.rename_session(&kid.id, "shell").unwrap_err();
        assert!(
            e.to_string().contains("among the ungrouped sessions"),
            "{e}"
        );
        let kid = ctx.move_session(&kid.id, Some("c")).unwrap();
        assert_eq!(ctx.rename_session(&kid.id, "shell").unwrap().title, "shell");
        let e = ctx
            .move_session(&kid.id, Some("a"))
            .unwrap_err()
            .to_string();
        assert!(e.starts_with("cannot move 'shell'"), "{e}");
        assert!(e.contains("in group 'a'"), "{e}");
        assert_eq!(
            ctx.get_session(&kid.id).unwrap().group.as_deref(),
            Some("c")
        );
        let e = ctx.move_session(&kid.id, None).unwrap_err().to_string();
        assert!(e.contains("among the ungrouped sessions"), "{e}");
        // deleting a group whose titles clash with ungrouped ones is refused
        let e = ctx.remove_group("c").unwrap_err().to_string();
        assert!(
            e.contains("cannot delete group 'c'") && e.contains("'shell'"),
            "{e}"
        );
        assert_eq!(
            ctx.get_session(&kid.id).unwrap().group.as_deref(),
            Some("c")
        );
        ctx.rename_session(&kid.id, "kid").unwrap();
        ctx.remove_group("c").unwrap();
        assert_eq!(ctx.get_session(&kid.id).unwrap().group, None);
        assert_eq!(ctx.resolve("/kid").unwrap().id, kid.id);
        assert_eq!(ctx.resolve("a/shell").unwrap().id, a.id);
        assert_eq!(ctx.resolve("/shell").unwrap().id, u.id);
    }

    #[test]
    fn tmux_names() {
        assert_eq!(
            tmux_name_for("0123abcd-ef01-4000-8000-000000000000"),
            "as-0123abcdef01"
        );
    }

    #[test]
    fn add_defaults_and_dedupes_titles() {
        let (dir, ctx) = test_ctx();
        let work = dir.path().join("proj");
        std::fs::create_dir(&work).unwrap();
        let a = add(&ctx, &work, None);
        let b = add(&ctx, &work, None);
        assert_eq!(a.title, "proj");
        assert_eq!(b.title, "proj-2");
        assert_eq!(a.tool, Tool::Shell);
        assert_eq!(a.status, Status::Stopped);
        assert!(a.tmux_session.starts_with("as-"));
        assert_ne!(a.tmux_session, b.tmux_session);
        // explicit duplicate title rejected
        let err = ctx
            .add_session(NewSession {
                path: work.clone(),
                title: Some("proj".into()),
                no_parent: true,
                ..NewSession::default()
            })
            .unwrap_err();
        assert!(err.to_string().contains("already exists"));
        // missing path rejected
        assert!(
            ctx.add_session(NewSession {
                path: dir.path().join("missing"),
                no_parent: true,
                ..NewSession::default()
            })
            .is_err()
        );
        // unknown tool / account rejected
        for (tool, account) in [(Some("nope"), None), (Some("claude"), Some("ghost"))] {
            assert!(
                ctx.add_session(NewSession {
                    path: work.clone(),
                    tool: tool.map(str::to_string),
                    account: account.map(str::to_string),
                    no_parent: true,
                    ..NewSession::default()
                })
                .is_err()
            );
        }
    }

    #[test]
    fn parent_and_children_and_groups() {
        let (dir, ctx) = test_ctx();
        let p = add(&ctx, dir.path(), Some("parent"));
        let c = ctx
            .add_session(NewSession {
                path: dir.path().to_path_buf(),
                title: Some("child".into()),
                group: Some("team".into()),
                parent: Some("parent".into()),
                ..NewSession::default()
            })
            .unwrap();
        assert_eq!(c.parent_id.as_deref(), Some(p.id.as_str()));
        assert_eq!(ctx.children(&p.id).unwrap().len(), 1);
        let groups = ctx.list_groups().unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].name, "team");
        let moved = ctx.move_session(&c.id, Some("other")).unwrap();
        assert_eq!(moved.group.as_deref(), Some("other"));
        ctx.remove_group("other").unwrap();
        assert_eq!(ctx.get_session(&c.id).unwrap().group, None);
        assert!(matches!(
            ctx.remove_group("other"),
            Err(Error::GroupNotFound(_))
        ));
        let renamed = ctx.rename_session(&c.id, "kid").unwrap();
        assert_eq!(renamed.title, "kid");
        assert!(ctx.rename_session(&c.id, "parent").is_err());
        let f = ListFilter {
            group: Some("team".into()),
            ..ListFilter::default()
        };
        assert!(ctx.list_sessions(&f).unwrap().is_empty());
    }

    #[test]
    fn acknowledge_only_clears_turn_complete() {
        let (dir, ctx) = test_ctx();
        let s = add(&ctx, dir.path(), Some("x"));
        ctx.db
            .set_status(
                &s.id,
                Status::Waiting,
                StatusSource::Hook,
                Some("permission_prompt"),
                1,
            )
            .unwrap();
        assert!(!ctx.acknowledge(&s.id).unwrap());
        ctx.db
            .set_status(
                &s.id,
                Status::Waiting,
                StatusSource::Hook,
                Some(DETAIL_TURN_COMPLETE),
                2,
            )
            .unwrap();
        assert!(ctx.acknowledge(&s.id).unwrap());
        assert_eq!(ctx.get_session(&s.id).unwrap().status, Status::Idle);
    }

    #[test]
    fn gc_removes_orphan_runtime_dirs_only() {
        let (dir, ctx) = test_ctx();
        let s = add(&ctx, dir.path(), Some("keep"));
        let keep = ctx.paths.session_runtime_dir(&s.id);
        let orphan = ctx.paths.session_runtime_dir("not-a-session");
        std::fs::create_dir_all(&keep).unwrap();
        std::fs::create_dir_all(&orphan).unwrap();
        std::fs::write(orphan.join("identity.md"), "x").unwrap();
        let dry = crate::core::gc::run(
            &ctx,
            crate::core::gc::GcOptions {
                dry_run: true,
                tmux: false,
            },
        )
        .unwrap();
        assert_eq!(dry.runtime_dirs.len(), 1);
        assert!(orphan.exists());
        let r = crate::core::gc::run(
            &ctx,
            crate::core::gc::GcOptions {
                dry_run: false,
                tmux: false,
            },
        )
        .unwrap();
        assert_eq!(r.runtime_dirs.len(), 1);
        assert!(!orphan.exists());
        assert!(keep.exists());
        // cheap gc is rate limited right after a full run
        assert!(crate::core::gc::cheap(&ctx).unwrap().is_none());
    }

    /// Many threads (each with its own connection) adding the same explicit
    /// title: exactly one wins. Defaulted titles never collide.
    #[test]
    fn concurrent_adds_keep_titles_unique() {
        let (dir, ctx) = test_ctx();
        let work = dir.path().join("w");
        std::fs::create_dir(&work).unwrap();
        let run = |explicit: bool| -> Vec<Result<Session>> {
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    // (sibling, not from_parts: it keeps the private socket)
                    let c = ctx.sibling().unwrap();
                    let work = work.clone();
                    std::thread::spawn(move || {
                        c.add_session(NewSession {
                            path: work,
                            title: explicit.then(|| "same".to_string()),
                            no_parent: true,
                            ..NewSession::default()
                        })
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        };
        let explicit = run(true);
        assert_eq!(explicit.iter().filter(|r| r.is_ok()).count(), 1);
        for r in explicit.iter().filter_map(|r| r.as_ref().err()) {
            assert!(r.to_string().contains("already exists"), "{r}");
        }
        let defaulted = run(false);
        assert!(defaulted.iter().all(Result::is_ok), "{defaulted:?}");
        let mut titles: Vec<String> = ctx
            .list_sessions(&ListFilter::default())
            .unwrap()
            .into_iter()
            .map(|s| s.title)
            .collect();
        assert_eq!(titles.len(), 9);
        titles.sort();
        titles.dedup();
        assert_eq!(titles.len(), 9, "{titles:?}");
    }

    #[test]
    fn archive_hides_and_blocks_start() {
        let (dir, ctx) = test_ctx();
        let s = add(&ctx, dir.path(), Some("old"));
        let a = ctx.archive_session(&s.id, false).unwrap();
        assert!(a.archived_at.is_some());
        // idempotent
        assert_eq!(
            ctx.archive_session(&s.id, false).unwrap().archived_at,
            a.archived_at
        );
        assert!(
            ctx.list_sessions(&ListFilter::default())
                .unwrap()
                .is_empty()
        );
        let all = ListFilter {
            include_archived: true,
            ..ListFilter::default()
        };
        assert_eq!(ctx.list_sessions(&all).unwrap().len(), 1);
        // still resolvable by title
        assert_eq!(ctx.resolve("old").unwrap().id, s.id);
        let err = ctx.start_session(&s.id).unwrap_err();
        assert!(err.to_string().contains("archived"), "{err}");
        assert_eq!(ctx.db.count_events(&s.id, "archived").unwrap(), 1);
        let u = ctx.unarchive_session(&s.id).unwrap();
        assert!(u.archived_at.is_none());
        assert_eq!(ctx.list_sessions(&ListFilter::default()).unwrap().len(), 1);
    }

    #[test]
    fn send_prefix_rules() {
        let mut sender = sample("aaaa0000-0000-4000-8000-000000000001", "boss");
        sender.tool = Tool::Claude;
        let mut agent = sample("bbbb0000-0000-4000-8000-000000000002", "kid");
        agent.tool = Tool::Claude;
        let shell = sample("cccc0000-0000-4000-8000-000000000003", "sh");
        let (t, from) = prefixed_message(Some(&sender), &agent, "run the tests");
        assert_eq!(
            t,
            "[agent-swarm from:aaaa0000-0000-4000-8000-000000000001] run the tests"
        );
        assert_eq!(from.as_deref(), Some(sender.id.as_str()));
        // not from a session, to a shell, or to itself: unchanged
        assert_eq!(prefixed_message(None, &agent, "x").0, "x");
        assert_eq!(prefixed_message(Some(&sender), &shell, "ls").0, "ls");
        assert_eq!(prefixed_message(Some(&agent), &agent, "x").0, "x");
        let custom = Session {
            tool: Tool::Custom("aider".into()),
            ..agent.clone()
        };
        assert!(prefixed_message(Some(&sender), &custom, "x").1.is_some());
    }

    #[test]
    fn rename_to_taken_title_is_rejected() {
        let (dir, ctx) = test_ctx();
        let a = add(&ctx, dir.path(), Some("a"));
        add(&ctx, dir.path(), Some("b"));
        let err = ctx.rename_session(&a.id, "b").unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");
        // renaming to its own title is a no-op, not an error
        assert_eq!(ctx.rename_session(&a.id, "a").unwrap().title, "a");
    }

    /// Review finding 15: a start whose `new-session` is slower than the
    /// default 5 s grace (a loaded machine, a systemd-run retry) is not
    /// recorded as a vanished session while tmux is still creating it.
    #[test]
    fn the_starting_grace_outlasts_a_slow_new_session() {
        let (dir, mut ctx) = test_ctx();
        ctx.tmux = Tmux::new(
            "tmux",
            ctx.tmux.socket_name(),
            Duration::from_millis(10_000),
        );
        assert!(ctx.reconcile_options().starting_grace_ms >= 21_000);
        let s = add(&ctx, dir.path(), Some("slow"));
        ctx.db
            .set_status(
                &s.id,
                Status::Starting,
                StatusSource::User,
                Some("launching"),
                now_ms() - 8_000,
            )
            .unwrap();
        let dry = ctx.status_pass_dry().unwrap();
        assert!(dry.changes.is_empty(), "{:?}", dry.changes);
    }

    const CONV: &str = "0a1b2c3d-1111-4222-8333-444455556666";

    /// A Claude session whose conversation has content (as hooks leave it).
    fn claude_with_conversation(
        ctx: &Context,
        dir: &Path,
        title: &str,
        group: Option<&str>,
    ) -> Session {
        let s = ctx
            .add_session(NewSession {
                path: dir.to_path_buf(),
                title: Some(title.into()),
                group: group.map(str::to_string),
                tool: Some("claude".into()),
                no_parent: true,
                ..NewSession::default()
            })
            .unwrap();
        ctx.db.set_tool_session(&s.id, Some(CONV), true).unwrap();
        ctx.get_session(&s.id).unwrap()
    }

    fn fork(
        ctx: &Context,
        id: &str,
        title: Option<&str>,
        group: Option<Option<&str>>,
    ) -> Result<Session> {
        ctx.fork_session(
            id,
            ForkOptions {
                title: title.map(str::to_string),
                group: group.map(|g| g.map(str::to_string)),
            },
        )
    }

    #[test]
    fn a_fork_is_a_peer_with_the_source_defaults_and_a_unique_title() {
        let (dir, mut ctx) = test_ctx();
        ctx.config
            .accounts
            .insert("work".into(), crate::core::config::AccountConfig::default());
        let boss = add(&ctx, dir.path(), Some("boss"));
        let src = ctx
            .add_session(NewSession {
                path: dir.path().to_path_buf(),
                title: Some("api".into()),
                group: Some("team".into()),
                tool: Some("claude".into()),
                account: Some("work".into()),
                parent: Some(boss.id.clone()),
                ..NewSession::default()
            })
            .unwrap();
        ctx.db.set_tool_session(&src.id, Some(CONV), true).unwrap();
        let src = ctx.get_session(&src.id).unwrap();

        let f = fork(&ctx, &src.id, None, None).unwrap();
        assert_eq!(f.title, "api-fork");
        assert_eq!(f.group.as_deref(), Some("team"));
        assert_eq!(f.path, src.path);
        assert_eq!(f.tool, Tool::Claude);
        assert_eq!(f.account.as_deref(), Some("work"));
        assert_eq!(f.parent_id, None, "a peer, not a child (of anyone)");
        assert_eq!(f.fork_from.as_deref(), Some(CONV));
        assert_eq!(f.tool_session_id, None);
        assert!(!f.tool_resumable);
        assert_eq!(f.status, Status::Stopped);
        assert_eq!(f.launch_gen, 0);
        assert!(!f.desired_running);
        assert_ne!(f.id, src.id);
        assert_ne!(f.tmux_session, src.tmux_session);
        // the default title is made unique within its group
        assert_eq!(fork(&ctx, &src.id, None, None).unwrap().title, "api-fork-2");
        assert_eq!(fork(&ctx, &src.id, None, None).unwrap().title, "api-fork-3");
        let other = fork(&ctx, &src.id, None, Some(Some(" other "))).unwrap();
        assert_eq!(
            (other.title.as_str(), other.group.as_deref()),
            ("api-fork", Some("other"))
        );
        let loose = fork(&ctx, &src.id, None, Some(None)).unwrap();
        assert_eq!((loose.title.as_str(), loose.group), ("api-fork", None));
        // an explicit title must be free in its group
        let e = fork(&ctx, &src.id, Some("api-fork"), None).unwrap_err();
        assert_eq!(
            e.to_string(),
            "a session titled 'api-fork' already exists in group 'team'"
        );
        let named = fork(&ctx, &src.id, Some(" spike "), None).unwrap();
        assert_eq!(named.title, "spike");
        // a fork of a fork that has its own conversation forks that one
        ctx.db
            .set_tool_session(
                &named.id,
                Some("99999999-1111-4222-8333-444455556666"),
                true,
            )
            .unwrap();
        ctx.db
            .write(|tx| {
                tx.execute(
                    "UPDATE sessions SET fork_from = NULL WHERE id = ?1",
                    [&named.id],
                )?;
                Ok(())
            })
            .unwrap();
        let again = fork(&ctx, &named.id, None, None).unwrap();
        assert_eq!(again.title, "spike-fork");
        assert_eq!(
            again.fork_from.as_deref(),
            Some("99999999-1111-4222-8333-444455556666")
        );
        // the source is only read
        assert_eq!(ctx.get_session(&src.id).unwrap(), src);
        assert!(ctx.children(&src.id).unwrap().is_empty());
        // a long title keeps the suffix within the limit
        let long = "x".repeat(MAX_TITLE);
        let lsrc = claude_with_conversation(&ctx, dir.path(), &long, None);
        let lf = fork(&ctx, &lsrc.id, None, None).unwrap();
        assert_eq!(lf.title.chars().count(), MAX_TITLE);
        assert!(lf.title.ends_with("-fork"), "{}", lf.title);
    }

    #[test]
    fn only_claude_sessions_with_a_conversation_can_be_forked() {
        let (dir, mut ctx) = test_ctx();
        let count = |ctx: &Context| {
            ctx.list_sessions(&ListFilter {
                include_archived: true,
                ..ListFilter::default()
            })
            .unwrap()
            .len()
        };
        let shell = add(&ctx, dir.path(), Some("sh"));
        let e = fork(&ctx, &shell.id, None, None).unwrap_err().to_string();
        assert_eq!(
            e,
            "only Claude sessions can be forked; 'sh' is a shell session"
        );
        let fresh = ctx
            .add_session(NewSession {
                path: dir.path().to_path_buf(),
                title: Some("fresh".into()),
                tool: Some("claude".into()),
                no_parent: true,
                ..NewSession::default()
            })
            .unwrap();
        let e = fork(&ctx, &fresh.id, None, None).unwrap_err().to_string();
        assert!(
            e.contains("'fresh' has no Claude conversation to fork yet"),
            "{e}"
        );
        // an id without content (a new conversation nobody wrote to yet)
        ctx.db
            .set_tool_session(&fresh.id, Some(CONV), false)
            .unwrap();
        let e = fork(&ctx, &fresh.id, None, None).unwrap_err().to_string();
        assert!(e.contains("has no Claude conversation to fork yet"), "{e}");
        // a fork that has not learned its own conversation yet
        let src = claude_with_conversation(&ctx, dir.path(), "src", None);
        let pending = fork(&ctx, &src.id, None, None).unwrap();
        let e = fork(&ctx, &pending.id, None, None).unwrap_err().to_string();
        assert!(
            e.contains("'src-fork' is a fork without a conversation of its own yet"),
            "{e}"
        );
        // an archived source can be forked (the fork is not archived)
        ctx.archive_session(&src.id, false).unwrap();
        let f = fork(&ctx, &src.id, None, None).unwrap();
        assert_eq!(f.archived_at, None);
        assert_eq!(f.title, "src-fork-2");
        // an invalid explicit title or group
        assert!(fork(&ctx, &src.id, Some("  "), None).is_err());
        assert!(fork(&ctx, &src.id, None, Some(Some(" "))).is_err());
        // an account no longer configured
        ctx.config
            .accounts
            .insert("gone".into(), crate::core::config::AccountConfig::default());
        let acc = ctx
            .add_session(NewSession {
                path: dir.path().to_path_buf(),
                title: Some("acc".into()),
                tool: Some("claude".into()),
                account: Some("gone".into()),
                no_parent: true,
                ..NewSession::default()
            })
            .unwrap();
        ctx.db.set_tool_session(&acc.id, Some(CONV), true).unwrap();
        ctx.config.accounts.remove("gone");
        let e = fork(&ctx, &acc.id, None, None).unwrap_err().to_string();
        assert!(e.contains("account 'gone', which is not configured"), "{e}");
        // a working directory that is gone
        let work = dir.path().join("vanishing");
        std::fs::create_dir(&work).unwrap();
        let v = claude_with_conversation(&ctx, &work, "v", None);
        std::fs::remove_dir(&work).unwrap();
        let e = fork(&ctx, &v.id, None, None).unwrap_err().to_string();
        assert!(e.contains("no longer exists"), "{e}");
        assert!(matches!(
            fork(&ctx, "no-such-id", None, None),
            Err(Error::SessionNotFound(_))
        ));
        // refusals create nothing
        let before = count(&ctx);
        let _ = fork(&ctx, &shell.id, None, None);
        let _ = fork(&ctx, &src.id, Some("src-fork"), None);
        assert_eq!(count(&ctx), before);
    }

    #[test]
    fn remove_deletes_runtime_dir() {
        let (dir, ctx) = test_ctx();
        let s = add(&ctx, dir.path(), Some("gone"));
        let rt = ctx.paths.session_runtime_dir(&s.id);
        std::fs::create_dir_all(&rt).unwrap();
        // no tmux server exists for this socket: is_running is false
        ctx.remove_session(&s.id, false).unwrap();
        assert!(!rt.exists());
        assert!(matches!(
            ctx.get_session(&s.id),
            Err(Error::SessionNotFound(_))
        ));
    }
}
