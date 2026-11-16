//! High-level session operations — the API front ends (CLI, TUI) use.
//!
//! All methods live on [`Context`]. Methods taking `id` expect an exact
//! session id; use [`Context::resolve`] to turn user input (id, id prefix or
//! title) into a [`Session`] first.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::core::Context;
use crate::core::error::{Error, Result};
use crate::core::hook::DETAIL_TURN_COMPLETE;
use crate::core::identity;
use crate::core::launch::{self, LaunchInputs, LaunchMode};
use crate::core::model::{Group, InboxItem, Session, Status, StatusSource, Tool};
use crate::core::tmux::{NewSessionSpec, ServerOptions};
use crate::core::util::{self, now_ms, short_id};

/// Request for [`Context::add_session`].
#[derive(Debug, Clone, Default)]
pub struct NewSession {
    /// Working directory (must exist; `~` is expanded).
    pub path: PathBuf,
    /// Defaults to the directory name (de-duplicated with `-2`, `-3`, ...).
    pub title: Option<String>,
    pub group: Option<String>,
    /// "claude", "shell" or a configured tool; defaults to `default_tool`.
    pub tool: Option<String>,
    /// Defaults to `default_account` for claude sessions.
    pub account: Option<String>,
    /// Parent session (id, id prefix or title). When `None` and
    /// `no_parent` is false, the current session (`$AGENT_SWARM_SESSION_ID`)
    /// becomes the parent.
    pub parent: Option<String>,
    pub no_parent: bool,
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
}

const MAX_TITLE: usize = 200;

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
    if g.chars().any(char::is_control) || g.len() > 100 {
        return Err(Error::Invalid("invalid group name".into()));
    }
    Ok(g.to_string())
}

/// Pure session lookup: exact id, exact tmux session name, exact title,
/// unique id prefix, then case-insensitive title. Ambiguity is an error
/// listing the candidates.
pub fn resolve_in(sessions: &[Session], query: &str) -> Result<Session> {
    let q = query.trim();
    if q.is_empty() {
        return Err(Error::SessionNotFound(query.to_string()));
    }
    let pick = |matches: Vec<&Session>| -> Option<Result<Session>> {
        match matches.len() {
            0 => None,
            1 => Some(Ok(matches[0].clone())),
            _ => Some(Err(Error::Ambiguous {
                query: q.to_string(),
                candidates: matches
                    .iter()
                    .map(|s| (s.id.clone(), s.title.clone()))
                    .collect(),
            })),
        }
    };
    if let Some(s) = sessions.iter().find(|s| s.id == q || s.tmux_session == q) {
        return Ok(s.clone());
    }
    if let Some(r) = pick(sessions.iter().filter(|s| s.title == q).collect()) {
        return r;
    }
    let lower = q.to_ascii_lowercase();
    if let Some(r) = pick(
        sessions
            .iter()
            .filter(|s| s.id.starts_with(&lower))
            .collect(),
    ) {
        return r;
    }
    if let Some(r) = pick(
        sessions
            .iter()
            .filter(|s| s.title.to_lowercase() == q.to_lowercase())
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
/// session (a restart racing the old process's exit) is waited for briefly.
fn ensure_conversation_free(s: &Session, conv: &str) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(3);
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
        if holders.is_empty() {
            return Ok(());
        }
        if Instant::now() >= deadline {
            log::warn!(
                "previous process of session {} still holds conversation {conv}; starting anyway",
                s.short_id()
            );
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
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
        Ok(self
            .db
            .list_sessions(f.include_archived)?
            .into_iter()
            .filter(|s| f.group.as_ref().is_none_or(|g| s.group.as_ref() == Some(g)))
            .filter(|s| f.status.is_none_or(|st| s.status == st))
            .collect())
    }

    /// Session by exact id.
    pub fn get_session(&self, id: &str) -> Result<Session> {
        self.db
            .get_session(id)?
            .ok_or_else(|| Error::SessionNotFound(id.to_string()))
    }

    /// Resolve user input (id, id prefix, tmux name or title).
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

    /// Whether the session's tmux session exists with a live pane.
    pub fn is_running(&self, s: &Session) -> Result<bool> {
        let snap = self.tmux.list_panes()?;
        Ok(snap.get(&s.tmux_session).is_some_and(|p| !p.dead))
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
        // The title is checked (and, when defaulted, de-duplicated) inside
        // the insert transaction; a unique index backs it up, so two
        // concurrent adds can never end up with the same title.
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
        let id = uuid::Uuid::new_v4().to_string();
        let now = now_ms();
        let s = Session {
            tmux_session: tmux_name_for(&id),
            id,
            title,
            path: path.to_string_lossy().into_owned(),
            group,
            tool,
            account,
            status: Status::Stopped,
            status_source: StatusSource::System,
            status_detail: Some("created".into()),
            status_updated_at: now,
            status_rev: 0,
            tool_session_id: None,
            tool_resumable: false,
            parent_id,
            created_at: now,
            last_activity_at: None,
            archived_at: None,
            launch_gen: 0,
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

    /// Write `<data>/tmux.conf` if its contents changed; returns its path.
    pub fn write_tmux_conf(&self) -> Result<PathBuf> {
        let opts = ServerOptions {
            history_limit: self.config.tmux.history_limit,
            detach_key: self.config.tmux.detach_key.clone(),
            load_user_config: self.config.tmux.load_user_config,
            home: util::home_dir(),
        };
        let text = opts.render();
        let p = self.paths.tmux_conf();
        if std::fs::read_to_string(&p).ok().as_deref() != Some(text.as_str()) {
            util::write_atomic(&p, text.as_bytes())
                .map_err(|e| Error::io(format!("writing {}", p.display()), e))?;
        }
        Ok(p)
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
        let snap = self.tmux.list_panes()?;
        if let Some(p) = snap.get(&s.tmux_session) {
            if !p.dead {
                return Err(Error::AlreadyRunning(s.title.clone()));
            }
            // A failed pane kept for diagnostics: clear it before relaunching.
            self.tmux.kill_session(&s.tmux_session)?;
        }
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
        let mode = if s.tool == Tool::Claude && s.tool_session_id.is_some() && s.tool_resumable {
            LaunchMode::Resume
        } else {
            LaunchMode::Fresh
        };
        if mode == LaunchMode::Resume {
            if let Some(conv) = &s.tool_session_id {
                ensure_conversation_free(&s, conv)?;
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
        self.clear_runtime_files(&s.id);
        for (path, contents) in &spec.files {
            util::write_atomic(path, contents.as_bytes())
                .map_err(|e| Error::io(format!("writing {}", path.display()), e))?;
        }
        let conf = self.write_tmux_conf()?;
        let now = now_ms();
        let detail = match spec.mode {
            LaunchMode::Fresh => "launching",
            LaunchMode::Resume => "resuming",
        };
        // DB first: a hook from a fast-starting tool must land *after* this.
        self.db.mark_starting(
            &s.id,
            spec.tool_session_id
                .as_deref()
                .or(s.tool_session_id.as_deref()),
            spec.mode == LaunchMode::Resume,
            launch_gen,
            Some(detail),
            now,
        )?;
        let res = self.tmux.new_session(&NewSessionSpec {
            name: &s.tmux_session,
            cwd: &spec.cwd,
            env: &spec.env,
            argv: &spec.argv,
            width: self.config.tmux.width,
            height: self.config.tmux.height,
            server_conf: Some(&conf),
        });
        if let Err(e) = res {
            let msg = format!("launch failed: {e}");
            log::error!("session {} ({}): {msg}", s.short_id(), s.title);
            self.db.set_status(
                &s.id,
                Status::Error,
                StatusSource::System,
                Some(&msg),
                now_ms(),
            )?;
            return Err(e.into());
        }
        log::info!(
            "started session {} ({}) mode={:?} argv={:?}",
            s.short_id(),
            s.title,
            spec.mode,
            spec.argv
        );
        self.get_session(id)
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

    /// Stop a session (kills its tmux session). Idempotent.
    pub fn stop_session(&self, id: &str) -> Result<Session> {
        let s = self.get_session(id)?;
        let killed = self.tmux.kill_session(&s.tmux_session)?;
        if killed || s.status.is_live() {
            self.db.set_status(
                &s.id,
                Status::Stopped,
                StatusSource::User,
                Some("stopped by user"),
                now_ms(),
            )?;
            log::info!("stopped session {} ({})", s.short_id(), s.title);
        }
        self.get_session(id)
    }

    /// Stop (if running) and start again; claude resumes its conversation.
    pub fn restart_session(&self, id: &str) -> Result<Session> {
        let s = self.get_session(id)?;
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

    /// Rename / regroup / (un)archive. A title used by another session is an
    /// "already exists" error (checked atomically by the database).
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
        if self.is_running(&s)? {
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

    /// Type `text` into the session (paste + Enter when `enter`).
    pub fn send_text(&self, id: &str, text: &str, enter: bool) -> Result<()> {
        let s = self.get_session(id)?;
        if !self.is_running(&s)? {
            return Err(Error::NotRunning(s.title));
        }
        self.tmux.send_text(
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

    /// Last `lines` lines of the session's pane (also works for a dead pane
    /// kept after a failure).
    pub fn capture_output(&self, id: &str, lines: usize, escapes: bool) -> Result<String> {
        let s = self.get_session(id)?;
        match self.tmux.capture_pane(&s.tmux_session, lines, escapes) {
            Ok(t) => Ok(t),
            Err(
                crate::core::tmux::TmuxError::SessionNotFound(_)
                | crate::core::tmux::TmuxError::NoServer(_),
            ) => Err(Error::NotRunning(s.title)),
            Err(e) => Err(e.into()),
        }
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
    pub fn launch_session(
        &self,
        req: NewSession,
        message: Option<&str>,
        wait: Duration,
    ) -> Result<LaunchOutcome> {
        let s = self.add_session(req)?;
        let s = self.start_session(&s.id)?;
        let Some(msg) = message.filter(|m| !m.trim().is_empty()) else {
            return Ok(LaunchOutcome {
                session: s,
                message_sent: false,
                note: None,
            });
        };
        match self.wait_until_ready(&s.id, wait) {
            Ok(_) => {
                self.send_text(&s.id, msg, true)?;
                Ok(LaunchOutcome {
                    session: self.get_session(&s.id)?,
                    message_sent: true,
                    note: None,
                })
            }
            Err(e) => Ok(LaunchOutcome {
                session: self.get_session(&s.id)?,
                message_sent: false,
                note: Some(format!("message not sent: {e}")),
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

    /// Delete a group; its sessions become ungrouped.
    pub fn remove_group(&self, name: &str) -> Result<()> {
        if self.db.delete_group(name)? {
            Ok(())
        } else {
            Err(Error::GroupNotFound(name.to_string()))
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
        let ctx = Context::from_parts(paths, config).unwrap();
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
        // duplicate titles are ambiguous
        let d = sample("dddd0000-0000-4000-8000-000000000000", "beta");
        let all = vec![a, b, c, d];
        assert!(matches!(
            resolve_in(&all, "beta"),
            Err(Error::Ambiguous { .. })
        ));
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
                    let paths = ctx.paths.clone();
                    let config = ctx.config.clone();
                    let work = work.clone();
                    std::thread::spawn(move || {
                        let c = Context::from_parts(paths, config).unwrap();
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
