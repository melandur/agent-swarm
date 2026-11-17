//! Claude Code hook handling (`agent-swarm hook <event>`).
//!
//! Claude runs the hook command (configured through the per-session
//! `--settings` file) with the event JSON on stdin. The handler must be fast
//! and must never disturb Claude: it opens the database, applies at most one
//! status update in one short transaction, prints nothing and always exits 0.

use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::time::Instant;

use rusqlite::{OptionalExtension, Transaction, params};
use serde::Deserialize;

use crate::core::db::{self, Db};
use crate::core::error::Result;
use crate::core::identity::{self, DoneMarker};
use crate::core::model::{Status, StatusSource};
use crate::core::perf;
use crate::core::util::{now_ms, short_id, truncate};

/// Claude Code hook events agent-swarm understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookEvent {
    SessionStart,
    UserPromptSubmit,
    PreToolUse,
    PostToolUse,
    PermissionRequest,
    Notification,
    Stop,
    StopFailure,
    SessionEnd,
}

impl HookEvent {
    /// Accepts `SessionStart`, `session-start`, `session_start`, any case.
    pub fn parse(s: &str) -> Option<HookEvent> {
        let n: String = s
            .chars()
            .filter(|c| *c != '-' && *c != '_')
            .collect::<String>()
            .to_ascii_lowercase();
        Some(match n.as_str() {
            "sessionstart" => HookEvent::SessionStart,
            "userpromptsubmit" => HookEvent::UserPromptSubmit,
            "pretooluse" => HookEvent::PreToolUse,
            "posttooluse" => HookEvent::PostToolUse,
            "permissionrequest" => HookEvent::PermissionRequest,
            "notification" => HookEvent::Notification,
            "stop" => HookEvent::Stop,
            "stopfailure" => HookEvent::StopFailure,
            "sessionend" => HookEvent::SessionEnd,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            HookEvent::SessionStart => "SessionStart",
            HookEvent::UserPromptSubmit => "UserPromptSubmit",
            HookEvent::PreToolUse => "PreToolUse",
            HookEvent::PostToolUse => "PostToolUse",
            HookEvent::PermissionRequest => "PermissionRequest",
            HookEvent::Notification => "Notification",
            HookEvent::Stop => "Stop",
            HookEvent::StopFailure => "StopFailure",
            HookEvent::SessionEnd => "SessionEnd",
        }
    }
}

/// The subset of the hook stdin JSON we use. Unknown fields are ignored;
/// a known field of another type than string reads as absent (see
/// [`HookPayload::from_json`]).
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct HookPayload {
    #[serde(deserialize_with = "lenient_str")]
    pub session_id: Option<String>,
    #[serde(deserialize_with = "lenient_str")]
    pub hook_event_name: Option<String>,
    #[serde(deserialize_with = "lenient_str")]
    pub transcript_path: Option<String>,
    #[serde(deserialize_with = "lenient_str")]
    pub cwd: Option<String>,
    /// Notification: permission_prompt, idle_prompt, elicitation_dialog, ...
    #[serde(deserialize_with = "lenient_str")]
    pub notification_type: Option<String>,
    #[serde(deserialize_with = "lenient_str")]
    pub message: Option<String>,
    /// SessionStart: startup | resume | clear | compact | fork
    #[serde(deserialize_with = "lenient_str")]
    pub source: Option<String>,
    /// SessionEnd: clear | resume | logout | prompt_input_exit | other
    #[serde(deserialize_with = "lenient_str")]
    pub reason: Option<String>,
    #[serde(deserialize_with = "lenient_str")]
    pub last_assistant_message: Option<String>,
    /// StopFailure: rate_limit, overloaded, ...
    #[serde(deserialize_with = "lenient_str")]
    pub error: Option<String>,
    #[serde(deserialize_with = "lenient_str")]
    pub tool_name: Option<String>,
}

/// What a hook event means for the session row.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HookOutcome {
    pub status: Option<Status>,
    pub detail: Option<String>,
    /// Claude's conversation id, when the payload carries one.
    pub tool_session_id: Option<String>,
    /// Some(true) when the conversation has content and can be resumed;
    /// Some(false) when a new empty conversation began.
    pub resumable: Option<bool>,
    /// Completion sentinel found in the final assistant message.
    pub done: Option<DoneMarker>,
    /// Inbox item for the parent (kind, body) besides `done`.
    pub notify_parent: Option<(&'static str, String)>,
}

/// Detail used for "turn finished, not looked at yet"; cleared by
/// [`crate::core::Context::acknowledge`].
pub const DETAIL_TURN_COMPLETE: &str = "turn-complete";

/// Inbox kind for a child that needs its parent (a `NEED:` line, or a final
/// message that ends with a question).
pub const KIND_URGENT: &str = "urgent";

/// Longest urgent text kept from the child's message.
const URGENT_MAX: usize = 300;

/// Longest child text (a done summary, an urgent or error message) in a
/// parent's inbox item.
const PARENT_TEXT_MAX: usize = 500;

/// agent-deck parity: a child's final message asks for the parent when it has
/// a line starting with `NEED:` or (unless it carries the completion
/// sentinel) ends with `?`. Returns the text for the parent.
pub fn detect_urgent(msg: &str, has_done_marker: bool) -> Option<String> {
    if let Some(line) = msg.lines().map(str::trim).find(|l| l.starts_with("NEED:")) {
        return Some(truncate(line, URGENT_MAX));
    }
    if has_done_marker {
        return None;
    }
    let tail = msg.trim_end();
    if !tail.ends_with('?') {
        return None;
    }
    let last = tail.lines().rev().map(str::trim).find(|l| !l.is_empty())?;
    Some(format!("question: {}", truncate(last, URGENT_MAX)))
}

/// Pure mapping from event + payload to the intended update.
pub fn map_event(ev: HookEvent, p: &HookPayload) -> HookOutcome {
    let mut o = HookOutcome {
        tool_session_id: p.session_id.clone().filter(|s| !s.is_empty()),
        ..HookOutcome::default()
    };
    match ev {
        HookEvent::SessionStart => {
            o.status = Some(Status::Idle);
            o.detail = p.source.clone();
            o.resumable = Some(matches!(
                p.source.as_deref(),
                Some("resume" | "compact" | "fork")
            ));
        }
        HookEvent::UserPromptSubmit | HookEvent::PreToolUse | HookEvent::PostToolUse => {
            o.status = Some(Status::Running);
            o.resumable = Some(true);
        }
        HookEvent::PermissionRequest => {
            o.status = Some(Status::Waiting);
            o.detail = Some(match &p.tool_name {
                Some(t) => format!("permission_prompt: {t}"),
                None => "permission_prompt".into(),
            });
        }
        HookEvent::Notification => {
            // idle_prompt fires after ~60 s at the prompt; keep whatever Stop
            // decided (waiting until acknowledged). Other types are ignored.
            if let Some(
                t @ ("permission_prompt"
                | "elicitation_dialog"
                | "elicitation_url_dialog"
                | "agent_needs_input"),
            ) = p.notification_type.as_deref()
            {
                o.status = Some(Status::Waiting);
                o.detail = Some(t.to_string());
            }
        }
        HookEvent::Stop => {
            o.status = Some(Status::Waiting);
            o.detail = Some(DETAIL_TURN_COMPLETE.into());
            o.resumable = Some(true);
            if let Some(msg) = p.last_assistant_message.as_deref() {
                o.done = identity::parse_done(msg);
                o.notify_parent = detect_urgent(msg, o.done.is_some()).map(|u| (KIND_URGENT, u));
            }
        }
        HookEvent::StopFailure => {
            let err = p.error.clone().unwrap_or_else(|| "unknown".into());
            o.status = Some(Status::Error);
            o.detail = Some(format!("api error: {err}"));
            o.notify_parent = Some(("error", format!("API error: {err}")));
        }
        HookEvent::SessionEnd => match p.reason.as_deref() {
            // /clear and interactive /resume end one conversation and start
            // another in the same process.
            Some("clear" | "resume") => {}
            r => {
                o.status = Some(Status::Stopped);
                o.detail = Some(format!("claude exited ({})", r.unwrap_or("other")));
            }
        },
    }
    o
}

/// Result of applying a hook (for tests/diagnostics).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Applied {
    UnknownSession,
    /// The hook came from an earlier launch of the session; ignored.
    Stale,
    /// Liveness facts say the session is stopped; hook ignored.
    IgnoredStopped,
    Unchanged,
    Updated,
}

/// Apply a hook outcome in one `BEGIN IMMEDIATE` transaction. `hook_gen` is the
/// launch generation embedded in the hook command (None = don't check).
pub fn apply(
    db: &Db,
    session_id: &str,
    hook_gen: Option<i64>,
    ev: HookEvent,
    o: &HookOutcome,
    now: i64,
) -> Result<Applied> {
    db.write(|tx| apply_tx(tx, session_id, hook_gen, ev, o, now))
}

fn apply_tx(
    tx: &Transaction<'_>,
    session_id: &str,
    hook_gen: Option<i64>,
    ev: HookEvent,
    o: &HookOutcome,
    now: i64,
) -> Result<Applied> {
    type Row = (
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
        bool,
        String,
        (i64, i64),
        Option<String>,
    );
    let row: Option<Row> = tx
        .query_row(
            "SELECT status, status_source, status_detail, parent_id, tool_session_id, tool_resumable, title, \
             launch_gen, ended_gen, fork_from FROM sessions WHERE id = ?1",
            [session_id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    (r.get(7)?, r.get(8)?),
                    r.get(9)?,
                ))
            },
        )
        .optional()?;
    let Some((
        status,
        source,
        detail,
        parent_id,
        tool_sid,
        resumable,
        title,
        (launch_gen, ended_gen),
        fork_from,
    )) = row
    else {
        return Ok(Applied::UnknownSession);
    };
    // A hook of another launch, or of this launch after its end was
    // recorded (a late SessionStart of a process that already died would
    // otherwise make the session look alive and get its end recorded twice).
    if hook_gen.is_some_and(|g| g != launch_gen || ended_gen >= launch_gen) {
        return Ok(Applied::Stale);
    }
    let status: Status = status.parse().unwrap_or(Status::Error);
    let source: StatusSource = source.parse().unwrap_or(StatusSource::System);

    // Once tmux or the user declared the session dead, only a new process
    // (SessionStart) may bring it back; late hooks from a dying process are
    // ignored so a stop is recorded exactly once.
    if matches!(status, Status::Stopped | Status::Error)
        && matches!(source, StatusSource::Tmux | StatusSource::User)
        && ev != HookEvent::SessionStart
    {
        return Ok(Applied::IgnoredStopped);
    }

    let mut changed = false;
    if let Some(origin) = fork_from.as_deref() {
        // A fork learns its own conversation id from the first hook that
        // carries an id other than the one it forks (SessionStart, source
        // `fork`): that becomes its conversation (resumable: a copy of one
        // that was) and the fork origin is cleared, so later starts resume
        // it. The origin's id is never taken as the fork's own: until its
        // own is known, a fork's next start forks again instead of
        // resuming the source's transcript.
        if let Some(id) = o
            .tool_session_id
            .as_deref()
            .filter(|id| !id.eq_ignore_ascii_case(origin))
        {
            tx.prepare_cached(
                "UPDATE sessions SET tool_session_id = ?2, tool_resumable = 1, fork_from = NULL \
                 WHERE id = ?1",
            )?
            .execute(params![session_id, id])?;
            db::insert_event_tx(
                tx,
                Some(session_id),
                "forked",
                Some(&format!("{origin} -> {id}")),
                now,
            )?;
            changed = true;
        }
    } else {
        let new_tool_sid = o.tool_session_id.clone().or(tool_sid.clone());
        let new_resumable = o.resumable.unwrap_or(resumable);
        if new_tool_sid != tool_sid || new_resumable != resumable {
            tx.prepare_cached(
                "UPDATE sessions SET tool_session_id = ?2, tool_resumable = ?3 WHERE id = ?1",
            )?
            .execute(params![session_id, new_tool_sid, new_resumable])?;
            changed = true;
        }
    }

    if let Some(to) = o.status {
        if to != status || o.detail != detail || source != StatusSource::Hook {
            tx.prepare_cached(
                "UPDATE sessions SET status = ?2, status_source = 'hook', status_detail = ?3, \
                 status_updated_at = ?4, status_rev = status_rev + 1, last_activity_at = ?4 WHERE id = ?1",
            )?
            .execute(params![session_id, to.as_str(), o.detail, now])?;
            if to != status {
                db::insert_event_tx(
                    tx,
                    Some(session_id),
                    &format!("status:{to}"),
                    Some(&format!("hook:{}", ev.as_str())),
                    now,
                )?;
            }
            changed = true;
        }
    }

    if let Some(parent) = parent_id.as_deref() {
        let parent_exists: bool = tx
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM sessions WHERE id = ?1)")?
            .query_row([parent], |r| r.get(0))?;
        if parent_exists {
            if let Some(d) = &o.done {
                let status = if d.ok { "ok" } else { "fail" };
                // bounded like the other items (the summary is one line of
                // the child's message, of any length)
                let summary = truncate(&d.summary, PARENT_TEXT_MAX);
                let body = format!(
                    "child {} ({}) done status={status}: {summary}",
                    title,
                    short_id(session_id),
                );
                let notice = format!("done status={status} summary={summary}");
                db::insert_inbox_notice_tx(
                    tx,
                    parent,
                    Some(session_id),
                    "done",
                    &body,
                    Some(&notice),
                    now,
                )?;
                changed = true;
            }
            if let Some((kind, msg)) = &o.notify_parent {
                let msg = truncate(msg, PARENT_TEXT_MAX);
                let body = format!("child {} ({}): {msg}", title, short_id(session_id));
                let notice = format!("{kind} {msg}");
                db::insert_inbox_notice_tx(
                    tx,
                    parent,
                    Some(session_id),
                    kind,
                    &body,
                    Some(&notice),
                    now,
                )?;
                changed = true;
            }
        }
    }
    Ok(if changed {
        Applied::Updated
    } else {
        Applied::Unchanged
    })
}

/// Maximum hook payload we read from stdin.
const MAX_STDIN: u64 = 32 * 1024 * 1024;

/// Arguments of `agent-swarm hook`.
#[derive(Debug, Clone, Default)]
pub struct HookArgs {
    pub event: String,
    pub session: Option<String>,
    pub hook_gen: Option<i64>,
    pub data_dir: Option<PathBuf>,
}

/// Longest a hook waits for a database lock (Claude cancels hooks after
/// [`crate::core::launch::HOOK_TIMEOUT_SECS`]; a status update that misses
/// the lock is dropped, the status pass's fallbacks cover it).
pub const HOOK_BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1_000);

/// Entry point for `agent-swarm hook <event>`. Never fails, never prints
/// (a panic is caught and logged).
pub fn run(args: &HookArgs) {
    let t = Instant::now();
    let res = std::panic::catch_unwind(|| {
        run_inner(
            &args.event,
            args.session.clone(),
            args.hook_gen,
            args.data_dir.clone(),
            t,
        )
    });
    match res {
        Ok(Ok(())) => {}
        Ok(Err(e)) => log::warn!("hook {} failed: {e}", args.event),
        Err(_) => log::error!("hook {} panicked", args.event),
    }
}

fn run_inner(
    event_arg: &str,
    session: Option<String>,
    hook_gen: Option<i64>,
    data_dir: Option<PathBuf>,
    t: Instant,
) -> Result<()> {
    let Some(session_id) = session.filter(|s| !s.is_empty()).or_else(|| {
        std::env::var(crate::core::launch::ENV_SESSION_ID)
            .ok()
            .filter(|s| !s.is_empty())
    }) else {
        log::debug!("hook {event_arg}: no session id; ignoring");
        return Ok(());
    };
    let payload = read_payload();
    let ev = HookEvent::parse(event_arg).or_else(|| {
        payload
            .hook_event_name
            .as_deref()
            .and_then(HookEvent::parse)
    });
    let Some(ev) = ev else {
        log::debug!("hook: unknown event '{event_arg}'");
        return Ok(());
    };
    let data_dir = match data_dir {
        Some(d) => d,
        None => crate::core::paths::Paths::from_env()?.data_dir,
    };
    let db_path = data_dir.join("agent-swarm.db");
    apply_from_path(&db_path, &session_id, hook_gen, ev, &payload, t)
}

fn apply_from_path(
    db_path: &Path,
    session_id: &str,
    hook_gen: Option<i64>,
    ev: HookEvent,
    payload: &HookPayload,
    t: Instant,
) -> Result<()> {
    // Never create, never migrate a store from inside a hook.
    let Some(db) = Db::open_for_hook(db_path, HOOK_BUSY_TIMEOUT)? else {
        log::debug!(
            "hook {}: no usable database at {} (missing or another schema version)",
            ev.as_str(),
            db_path.display()
        );
        return Ok(());
    };
    let outcome = map_event(ev, payload);
    let now = now_ms();
    let applied = db.write(|tx| {
        let a = apply_tx(tx, session_id, hook_gen, ev, &outcome, now)?;
        // Merge this process's perf counters in the same transaction.
        perf::record("hook.total", t.elapsed());
        db::merge_metrics_tx(tx, &perf::take(), now)?;
        Ok(a)
    })?;
    log::debug!(
        "hook {} for {} -> {:?} ({:?}) in {:?}",
        ev.as_str(),
        short_id(session_id),
        outcome.status,
        applied,
        t.elapsed()
    );
    Ok(())
}

fn read_payload() -> HookPayload {
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        return HookPayload::default();
    }
    let mut buf = Vec::new();
    if stdin.lock().take(MAX_STDIN).read_to_end(&mut buf).is_err() {
        return HookPayload::default();
    }
    if buf.iter().all(u8::is_ascii_whitespace) {
        return HookPayload::default();
    }
    HookPayload::from_json(&buf)
}

impl HookPayload {
    /// Parse a hook's stdin leniently: a field of an unexpected type is
    /// ignored on its own (the others are kept), and a lone UTF-16
    /// surrogate escape (`\ud83d`, what `JSON.stringify` emits for a string
    /// cut inside a surrogate pair) becomes U+FFFD instead of failing the
    /// whole payload. Anything else that is not JSON gives an empty payload.
    pub fn from_json(buf: &[u8]) -> HookPayload {
        match serde_json::from_slice(buf) {
            Ok(p) => p,
            Err(e) => match repair_surrogates(buf).map(|b| serde_json::from_slice(&b)) {
                Some(Ok(p)) => p,
                _ => {
                    log::debug!("hook payload is not valid JSON: {e}");
                    HookPayload::default()
                }
            },
        }
    }
}

/// A payload field: its string, or `None` for any other JSON type (so one
/// mistyped field never fails the whole payload).
fn lenient_str<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Ok(match serde_json::Value::deserialize(d)? {
        serde_json::Value::String(s) => Some(s),
        _ => None,
    })
}

/// `buf` with every unpaired UTF-16 surrogate escape (`\uD800`-`\uDFFF`
/// not forming a pair) replaced by the escape of U+FFFD; `None` when there was none.
/// Backslashes only occur inside JSON strings, so escapes are found by a
/// plain scan (`\\` is skipped as a pair).
fn repair_surrogates(buf: &[u8]) -> Option<Vec<u8>> {
    fn hex4(b: &[u8]) -> Option<u16> {
        let s = std::str::from_utf8(b.get(..4)?).ok()?;
        u16::from_str_radix(s, 16).ok()
    }
    let unicode_escape = |i: usize| -> Option<u16> {
        (buf.get(i) == Some(&b'\\') && buf.get(i + 1) == Some(&b'u'))
            .then(|| hex4(&buf[i + 2..]))
            .flatten()
    };
    let mut out = Vec::with_capacity(buf.len());
    let mut changed = false;
    let mut i = 0;
    while i < buf.len() {
        if buf[i] != b'\\' {
            out.push(buf[i]);
            i += 1;
            continue;
        }
        match unicode_escape(i) {
            Some(0xD800..=0xDBFF) => {
                if matches!(unicode_escape(i + 6), Some(0xDC00..=0xDFFF)) {
                    out.extend_from_slice(&buf[i..i + 12]);
                    i += 12;
                } else {
                    out.extend_from_slice(b"\\uFFFD");
                    changed = true;
                    i += 6;
                }
            }
            Some(0xDC00..=0xDFFF) => {
                out.extend_from_slice(b"\\uFFFD");
                changed = true;
                i += 6;
            }
            _ => {
                // any other escape: copy it whole (`\\` must not start one)
                let end = (i + 2).min(buf.len());
                out.extend_from_slice(&buf[i..end]);
                i = end;
            }
        }
    }
    changed.then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::db::tests::sample;
    use crate::core::model::Tool;

    fn payload(json: &str) -> HookPayload {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn parse_event_names() {
        assert_eq!(
            HookEvent::parse("SessionStart"),
            Some(HookEvent::SessionStart)
        );
        assert_eq!(
            HookEvent::parse("session-start"),
            Some(HookEvent::SessionStart)
        );
        assert_eq!(
            HookEvent::parse("user_prompt_submit"),
            Some(HookEvent::UserPromptSubmit)
        );
        assert_eq!(HookEvent::parse("STOP"), Some(HookEvent::Stop));
        assert_eq!(
            HookEvent::parse("stop-failure"),
            Some(HookEvent::StopFailure)
        );
        assert_eq!(HookEvent::parse("bogus"), None);
        for ev in crate::core::launch::CLAUDE_HOOK_EVENTS {
            assert_eq!(HookEvent::parse(ev).map(|e| e.as_str()), Some(*ev));
        }
    }

    #[test]
    fn mapping_table() {
        let none = HookPayload::default();
        assert_eq!(
            map_event(HookEvent::SessionStart, &none).status,
            Some(Status::Idle)
        );
        assert_eq!(
            map_event(HookEvent::UserPromptSubmit, &none).status,
            Some(Status::Running)
        );
        assert_eq!(
            map_event(HookEvent::PreToolUse, &none).status,
            Some(Status::Running)
        );
        assert_eq!(
            map_event(HookEvent::PostToolUse, &none).status,
            Some(Status::Running)
        );
        assert_eq!(
            map_event(HookEvent::PermissionRequest, &none).status,
            Some(Status::Waiting)
        );
        let stop = map_event(HookEvent::Stop, &none);
        assert_eq!(stop.status, Some(Status::Waiting));
        assert_eq!(stop.detail.as_deref(), Some(DETAIL_TURN_COMPLETE));
        assert_eq!(
            map_event(HookEvent::StopFailure, &none).status,
            Some(Status::Error)
        );
        assert_eq!(
            map_event(HookEvent::SessionEnd, &none).status,
            Some(Status::Stopped)
        );

        let perm = payload(
            r#"{"hook_event_name":"Notification","notification_type":"permission_prompt","message":"Claude needs your permission"}"#,
        );
        assert_eq!(
            map_event(HookEvent::Notification, &perm).status,
            Some(Status::Waiting)
        );
        let idle = payload(r#"{"notification_type":"idle_prompt"}"#);
        assert_eq!(map_event(HookEvent::Notification, &idle).status, None);
        let other = payload(r#"{"notification_type":"auth_success"}"#);
        assert_eq!(map_event(HookEvent::Notification, &other).status, None);

        let clear = payload(r#"{"reason":"clear"}"#);
        assert_eq!(map_event(HookEvent::SessionEnd, &clear).status, None);
        let exit = payload(r#"{"reason":"prompt_input_exit"}"#);
        assert_eq!(
            map_event(HookEvent::SessionEnd, &exit).status,
            Some(Status::Stopped)
        );

        let resume = payload(r#"{"source":"resume","session_id":"abc"}"#);
        let o = map_event(HookEvent::SessionStart, &resume);
        assert_eq!(o.resumable, Some(true));
        assert_eq!(o.tool_session_id.as_deref(), Some("abc"));
        let fresh = payload(r#"{"source":"startup"}"#);
        assert_eq!(
            map_event(HookEvent::SessionStart, &fresh).resumable,
            Some(false)
        );
    }

    #[test]
    fn stop_with_sentinel_and_unknown_fields() {
        let p = payload(
            r#"{"session_id":"x","stop_hook_active":false,"background_tasks":[],"last_assistant_message":"done.\n===AGENT_SWARM_DONE=== status=ok summary=all green","future_field":{"a":1}}"#,
        );
        let o = map_event(HookEvent::Stop, &p);
        let d = o.done.unwrap();
        assert!(d.ok);
        assert_eq!(d.summary, "all green");
    }

    fn setup() -> Db {
        let db = Db::open_in_memory().unwrap();
        let mut parent = sample("parent", "boss");
        parent.status = Status::Idle;
        db.insert_session(&parent).unwrap();
        let mut s = sample("child", "worker");
        s.tool = Tool::Claude;
        s.status = Status::Starting;
        s.status_source = StatusSource::User;
        s.parent_id = Some("parent".into());
        db.insert_session(&s).unwrap();
        db
    }

    #[test]
    fn apply_updates_status_and_ids() {
        let db = setup();
        let p = payload(r#"{"session_id":"conv-1","source":"startup"}"#);
        let o = map_event(HookEvent::SessionStart, &p);
        assert_eq!(
            apply(&db, "child", None, HookEvent::SessionStart, &o, 10).unwrap(),
            Applied::Updated
        );
        let s = db.get_session("child").unwrap().unwrap();
        assert_eq!(s.status, Status::Idle);
        assert_eq!(s.status_source, StatusSource::Hook);
        assert_eq!(s.tool_session_id.as_deref(), Some("conv-1"));
        assert!(!s.tool_resumable);

        let o = map_event(
            HookEvent::UserPromptSubmit,
            &payload(r#"{"session_id":"conv-1"}"#),
        );
        assert_eq!(
            apply(&db, "child", None, HookEvent::UserPromptSubmit, &o, 11).unwrap(),
            Applied::Updated
        );
        let s = db.get_session("child").unwrap().unwrap();
        assert_eq!(s.status, Status::Running);
        assert!(s.tool_resumable);
        // a repeated PreToolUse is a no-op (no write)
        let rev = s.status_rev;
        let o = map_event(
            HookEvent::PreToolUse,
            &payload(r#"{"session_id":"conv-1"}"#),
        );
        assert_eq!(
            apply(&db, "child", None, HookEvent::PreToolUse, &o, 12).unwrap(),
            Applied::Unchanged
        );
        assert_eq!(db.get_session("child").unwrap().unwrap().status_rev, rev);
    }

    #[test]
    fn done_sentinel_goes_to_parent_inbox() {
        let db = setup();
        let p = payload(
            r#"{"last_assistant_message":"===AGENT_SWARM_DONE=== status=fail summary=could not build"}"#,
        );
        let o = map_event(HookEvent::Stop, &p);
        apply(&db, "child", None, HookEvent::Stop, &o, 10).unwrap();
        let inbox = db.drain_inbox("parent").unwrap();
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox[0].kind, "done");
        assert!(
            inbox[0].body.contains("status=fail: could not build"),
            "{}",
            inbox[0].body
        );
    }

    #[test]
    fn urgent_detection() {
        assert_eq!(
            detect_urgent(
                "working on it\nNEED: the API key for staging\nthanks",
                false
            )
            .as_deref(),
            Some("NEED: the API key for staging")
        );
        assert_eq!(
            detect_urgent(
                "I found two options.\nShould I use the first one?  \n",
                false
            )
            .as_deref(),
            Some("question: Should I use the first one?")
        );
        assert_eq!(detect_urgent("All done.", false), None);
        assert_eq!(detect_urgent("is NEED: not at line start?", true), None);
        // a question mark inside the message is not a question at the end
        assert_eq!(detect_urgent("Why? Because.\nDone.", false), None);
        // with the completion sentinel only an explicit NEED: line counts
        let done = "ok?\n===AGENT_SWARM_DONE=== status=ok summary=what next?";
        assert_eq!(detect_urgent(done, true), None);
        let o = map_event(
            HookEvent::Stop,
            &payload(r#"{"last_assistant_message":"Which branch should I use?"}"#),
        );
        assert_eq!(
            o.notify_parent,
            Some((KIND_URGENT, "question: Which branch should I use?".into()))
        );
        assert_eq!(o.status, Some(Status::Waiting));
    }

    #[test]
    fn urgent_and_done_reach_parent_with_notices() {
        let db = setup();
        let p = payload(
            r#"{"last_assistant_message":"NEED: a decision on the schema\n===AGENT_SWARM_DONE=== status=ok summary=half done"}"#,
        );
        let o = map_event(HookEvent::Stop, &p);
        apply(&db, "child", None, HookEvent::Stop, &o, 10).unwrap();
        let mut pending = db.pending_wakes().unwrap();
        pending.sort_by(|a, b| a.kind.cmp(&b.kind));
        let kinds: Vec<&str> = pending.iter().map(|p| p.kind.as_str()).collect();
        assert_eq!(kinds, vec!["done", "urgent"]);
        assert_eq!(
            pending[0].notice.as_deref(),
            Some("done status=ok summary=half done")
        );
        assert_eq!(
            pending[1].notice.as_deref(),
            Some("urgent NEED: a decision on the schema")
        );
        assert!(pending[1].body.contains("worker"), "{}", pending[1].body);
        // no parent: nothing is posted
        let o = map_event(
            HookEvent::Stop,
            &payload(r#"{"last_assistant_message":"Anyone there?"}"#),
        );
        apply(&db, "parent", None, HookEvent::Stop, &o, 11).unwrap();
        assert_eq!(db.pending_wakes().unwrap().len(), 2);
    }

    #[test]
    fn late_hooks_after_stop_are_ignored() {
        let db = setup();
        db.set_status(
            "child",
            Status::Stopped,
            StatusSource::Tmux,
            Some("tmux session gone"),
            5,
        )
        .unwrap();
        let o = map_event(HookEvent::PostToolUse, &HookPayload::default());
        assert_eq!(
            apply(&db, "child", None, HookEvent::PostToolUse, &o, 6).unwrap(),
            Applied::IgnoredStopped
        );
        assert_eq!(
            db.get_session("child").unwrap().unwrap().status,
            Status::Stopped
        );
        assert_eq!(db.count_events("child", "status:stopped").unwrap(), 1);
        // a hook-reported error (StopFailure) does not block later hooks
        db.set_status("child", Status::Error, StatusSource::Hook, None, 7)
            .unwrap();
        assert_eq!(
            apply(&db, "child", None, HookEvent::PostToolUse, &o, 8).unwrap(),
            Applied::Updated
        );
    }

    #[test]
    fn stale_generation_is_ignored() {
        let db = setup();
        // two launches (the first ended by a restart): the second is current
        for g in [1, 2] {
            assert!(
                db.mark_starting("child", None, false, g, Some("launching"), 1)
                    .unwrap()
            );
            if g == 1 {
                db.close_launch("child", "restarting", 1).unwrap();
            }
        }
        // a late SessionEnd from the previous process (hook_gen 1)
        let end = map_event(HookEvent::SessionEnd, &HookPayload::default());
        assert_eq!(
            apply(&db, "child", Some(1), HookEvent::SessionEnd, &end, 2).unwrap(),
            Applied::Stale
        );
        assert_eq!(
            db.get_session("child").unwrap().unwrap().status,
            Status::Starting
        );
        let start = map_event(HookEvent::SessionStart, &HookPayload::default());
        assert_eq!(
            apply(&db, "child", Some(2), HookEvent::SessionStart, &start, 3).unwrap(),
            Applied::Updated
        );
        assert_eq!(
            db.get_session("child").unwrap().unwrap().status,
            Status::Idle
        );
    }

    const SRC: &str = "aaaaaaaa-0000-4000-8000-000000000001";
    const OWN: &str = "bbbbbbbb-0000-4000-8000-000000000002";

    /// A fork (no conversation of its own yet, `fork_from` set) starting.
    fn with_fork(db: &Db) {
        let mut f = sample("fork", "worker-fork");
        f.tool = Tool::Claude;
        f.fork_from = Some(SRC.into());
        db.insert_session(&f).unwrap();
        assert!(
            db.mark_starting("fork", None, false, 1, Some("forking"), 1)
                .unwrap()
        );
    }

    /// A fork learns its own conversation id from the first hook that
    /// carries one other than the conversation it forks; the source's id
    /// is never taken as its own.
    #[test]
    fn a_fork_learns_its_own_conversation_id() {
        let db = setup();
        with_fork(&db);
        let fork = || db.get_session("fork").unwrap().unwrap();
        for p in [
            format!(r#"{{"session_id":"{SRC}","source":"resume"}}"#),
            format!(r#"{{"session_id":"{}"}}"#, SRC.to_uppercase()),
            "{}".to_string(),
        ] {
            let o = map_event(HookEvent::SessionStart, &payload(&p));
            apply(&db, "fork", Some(1), HookEvent::SessionStart, &o, 10).unwrap();
            assert_eq!(fork().fork_from.as_deref(), Some(SRC), "{p}");
            assert_eq!(fork().tool_session_id, None, "{p}");
            assert!(!fork().tool_resumable, "{p}");
        }
        let p = format!(r#"{{"session_id":"{OWN}","source":"fork"}}"#);
        let o = map_event(HookEvent::SessionStart, &payload(&p));
        assert_eq!(
            apply(&db, "fork", Some(1), HookEvent::SessionStart, &o, 11).unwrap(),
            Applied::Updated
        );
        let s = fork();
        assert_eq!(s.fork_from, None);
        assert_eq!(s.tool_session_id.as_deref(), Some(OWN));
        assert!(s.tool_resumable);
        assert_eq!(s.status, Status::Idle);
        assert_eq!(db.count_events("fork", "forked").unwrap(), 1);
        // a peer, not a child: its completion reaches no inbox
        let o = map_event(
            HookEvent::Stop,
            &payload(r#"{"last_assistant_message":"===AGENT_SWARM_DONE=== status=ok summary=x"}"#),
        );
        apply(&db, "fork", Some(1), HookEvent::Stop, &o, 12).unwrap();
        assert!(db.pending_wakes().unwrap().is_empty());
        // from now on an ordinary session (a /clear moves it on)
        let p = r#"{"session_id":"cccccccc-0000-4000-8000-000000000003","source":"clear"}"#;
        let o = map_event(HookEvent::SessionStart, &payload(p));
        apply(&db, "fork", Some(1), HookEvent::SessionStart, &o, 13).unwrap();
        assert_eq!(
            fork().tool_session_id.as_deref(),
            Some("cccccccc-0000-4000-8000-000000000003")
        );
    }

    /// Any hook of the fork's launch with its new id teaches it (should
    /// SessionStart name the source); a hook of a launch whose end is
    /// recorded teaches nothing: the next start forks again.
    #[test]
    fn a_fork_learns_its_id_only_from_its_current_launch() {
        let db = setup();
        with_fork(&db);
        db.mark_stopped_by_user("fork", "stopped by user", 2)
            .unwrap();
        let p = format!(r#"{{"session_id":"{OWN}","source":"fork"}}"#);
        let o = map_event(HookEvent::SessionStart, &payload(&p));
        assert_eq!(
            apply(&db, "fork", Some(1), HookEvent::SessionStart, &o, 3).unwrap(),
            Applied::Stale
        );
        let s = db.get_session("fork").unwrap().unwrap();
        assert_eq!(s.fork_from.as_deref(), Some(SRC));
        assert_eq!(s.tool_session_id, None);
        // the next launch: its first prompt carries the new id
        assert!(
            db.mark_starting("fork", None, false, 2, Some("forking"), 4)
                .unwrap()
        );
        let o = map_event(
            HookEvent::UserPromptSubmit,
            &payload(&format!(r#"{{"session_id":"{OWN}"}}"#)),
        );
        apply(&db, "fork", Some(2), HookEvent::UserPromptSubmit, &o, 5).unwrap();
        let s = db.get_session("fork").unwrap().unwrap();
        assert_eq!(s.fork_from, None);
        assert_eq!(s.tool_session_id.as_deref(), Some(OWN));
        assert!(s.tool_resumable);
        assert_eq!(s.status, Status::Running);
    }

    /// A mistyped field reads as absent on its own; a lone surrogate escape
    /// becomes U+FFFD; anything else that is not JSON is an empty payload.
    #[test]
    fn payloads_are_parsed_leniently() {
        let p = HookPayload::from_json(
            br#"{"session_id":"s","tool_name":{"a":1},"reason":[1],"last_assistant_message":"NEED: x"}"#,
        );
        assert_eq!(p.session_id.as_deref(), Some("s"));
        assert_eq!(p.tool_name, None);
        assert_eq!(p.reason, None);
        assert_eq!(p.last_assistant_message.as_deref(), Some("NEED: x"));
        let p = HookPayload::from_json(
            br#"{"session_id":"s","last_assistant_message":"cut \ud83d|\udc00|\ud83d\ude00|\\ud83d"}"#,
        );
        assert_eq!(p.session_id.as_deref(), Some("s"));
        assert_eq!(
            p.last_assistant_message.as_deref(),
            Some("cut \u{fffd}|\u{fffd}|\u{1f600}|\\ud83d")
        );
        assert_eq!(repair_surrogates(br#"{"a":"\ud83d\ude00 \\u12"}"#), None);
        assert_eq!(HookPayload::from_json(b"{\"session_id\":").session_id, None);
    }

    /// A done summary of any length is bounded in the parent's inbox.
    #[test]
    fn done_summaries_are_bounded() {
        let db = setup();
        let msg = format!(
            "===AGENT_SWARM_DONE=== status=ok summary={}",
            "s".repeat(10_000)
        );
        let p = HookPayload {
            last_assistant_message: Some(msg),
            ..HookPayload::default()
        };
        let o = map_event(HookEvent::Stop, &p);
        apply(&db, "child", None, HookEvent::Stop, &o, 10).unwrap();
        let item = &db.pending_wakes().unwrap()[0];
        assert!(
            item.body.chars().count() < PARENT_TEXT_MAX + 100,
            "{}",
            item.body.len()
        );
        let notice = item.notice.as_deref().unwrap();
        assert!(
            notice.chars().count() < PARENT_TEXT_MAX + 50,
            "{}",
            notice.len()
        );
    }

    #[test]
    fn unknown_session() {
        let db = setup();
        let o = map_event(HookEvent::Stop, &HookPayload::default());
        assert_eq!(
            apply(&db, "nope", None, HookEvent::Stop, &o, 1).unwrap(),
            Applied::UnknownSession
        );
    }
}
