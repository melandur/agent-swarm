//! `agent-swarm import agent-deck`: bring agent-deck sessions over.
//!
//! agent-deck (the Go tool this replaces) keeps its sessions in
//! `<data>/profiles/<profile>/state.db` (SQLite, WAL mode, in active use).
//! That database is opened strictly read-only (`SQLITE_OPEN_READ_ONLY` plus
//! `query_only`); a read-only connection never checkpoints or writes it.
//!
//! What is read (agent-deck 1.16.x schema; missing columns fall back to
//! defaults, so older and newer versions work too):
//!
//! * `instances`: `id`, `title`, `project_path`, `group_path`, `sort_order`,
//!   `tool`, `command`, `status`, `created_at` / `last_accessed` /
//!   `archived_at` (unix seconds, 0 = unset), `parent_session_id`,
//!   `account`, `is_conductor`, and the `tool_data` JSON blob. The Claude
//!   conversation id lives in `tool_data.claude_session_id` (the uuid agent-deck
//!   passes as `claude --session-id/--resume`); `tool_data.last_activity_at`
//!   is unix seconds.
//! * `session_links` (`harness = 'claude'`, `native_id`): fallback for the
//!   conversation id.
//! * `groups`: `path` (key used by `instances.group_path`, `/`-nested),
//!   `name`, `expanded`, `sort_order`.
//! * `metadata.schema_version`, for the report.
//!
//! Imported sessions are created `stopped` and are never started here. Each
//! row records its source (`imported_from = 'agent-deck:<id>'`), so running
//! the import again does not duplicate anything: rows never started in
//! agent-swarm are refreshed (conversation id, account, activity), others
//! are left alone.
//!
//! Titles are unique within a group in agent-swarm, as in agent-deck, so a
//! session keeps its agent-deck title. Only when that title is already
//! taken in the same group (by an agent-swarm session, or by an older
//! agent-deck session of that group: titles go to the oldest first) does it
//! get `-<first 4 chars of its agent-deck id>` (8 chars, then `-2`, `-3`, ...
//! if that is taken too): deterministic, stable across runs, and traceable
//! to the source row.
//!
//! Earlier versions kept titles globally unique and suffixed every
//! duplicate. Running the import again renames such a session back: an
//! imported session whose title is exactly `<agent-deck title>-<first 4 (or
//! 8) chars of its id>` gets the agent-deck title, if that is free in its
//! (current agent-swarm) group. Any other title (a session the user
//! renamed) is left alone.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::types::Value;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::Serialize;

use crate::core::Context;
use crate::core::config::Config;
use crate::core::db::{insert_event_tx, insert_session_tx, title_holder_tx};
use crate::core::error::{Error, Result};
use crate::core::manager::tmux_name_for;
use crate::core::model::{Session, Status, StatusSource, Tool};
use crate::core::procscan::{self, Holder};
use crate::core::util::{self, now_ms, short_id, truncate};

/// Prefix of `sessions.imported_from` for rows that came from agent-deck.
pub const SOURCE_PREFIX: &str = "agent-deck:";

/// Longest title taken over (room is left for a disambiguation suffix).
const TITLE_MAX: usize = 190;

// ----- locations ------------------------------------------------------------

/// agent-deck's data directory: `$XDG_DATA_HOME/agent-deck`, else
/// `~/.local/share/agent-deck`.
pub fn default_data_dir(env: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    xdg_dir(&env, "XDG_DATA_HOME", ".local/share")
}

/// agent-deck's config file: `$XDG_CONFIG_HOME/agent-deck/config.toml`, else
/// `~/.config/agent-deck/config.toml`.
pub fn default_config_file(env: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    xdg_dir(&env, "XDG_CONFIG_HOME", ".config").map(|d| d.join("config.toml"))
}

fn xdg_dir(env: &impl Fn(&str) -> Option<String>, var: &str, fallback: &str) -> Option<PathBuf> {
    if let Some(v) = env(var).filter(|v| Path::new(v).is_absolute()) {
        return Some(PathBuf::from(v).join("agent-deck"));
    }
    env("HOME")
        .filter(|h| !h.is_empty())
        .map(|h| PathBuf::from(h).join(fallback).join("agent-deck"))
}

/// `--from` may name agent-deck's data directory or a `state.db` directly.
pub fn resolve_db_path(from: &Path, profile: &str) -> PathBuf {
    if from.is_file() {
        from.to_path_buf()
    } else {
        from.join("profiles").join(profile).join("state.db")
    }
}

// ----- source model -----------------------------------------------------------

/// One agent-deck session (`instances` row).
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct DeckInstance {
    pub id: String,
    pub title: String,
    pub project_path: String,
    pub group_path: String,
    pub sort_order: i64,
    pub tool: String,
    pub command: String,
    pub status: String,
    /// Unix seconds.
    pub created_at: i64,
    pub last_accessed: i64,
    pub parent_id: String,
    pub account: String,
    /// Unix seconds; 0 = not archived.
    pub archived_at: i64,
    pub is_conductor: bool,
    /// From `tool_data.claude_session_id` (or `session_links`).
    pub claude_session_id: Option<String>,
    /// `tool_data.last_activity_at`, unix seconds.
    pub last_activity_at: i64,
}

/// One agent-deck group.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DeckGroup {
    pub path: String,
    pub name: String,
    pub expanded: bool,
    pub sort_order: i64,
}

/// Everything read from agent-deck's database (one read transaction).
#[derive(Debug, Clone, Default, Serialize)]
pub struct DeckData {
    pub schema_version: Option<String>,
    pub instances: Vec<DeckInstance>,
    pub groups: Vec<DeckGroup>,
}

fn text(v: Value) -> String {
    match v {
        Value::Text(s) => s,
        Value::Integer(i) => i.to_string(),
        Value::Real(f) => f.to_string(),
        Value::Blob(b) => String::from_utf8_lossy(&b).into_owned(),
        Value::Null => String::new(),
    }
}

fn int(v: Value) -> i64 {
    match v {
        Value::Integer(i) => i,
        // Truncation is the intent for odd REAL timestamps.
        Value::Real(f) => f as i64,
        Value::Text(s) => s.trim().parse().unwrap_or(0),
        Value::Blob(_) | Value::Null => 0,
    }
}

fn table_exists(conn: &Connection, table: &str) -> rusqlite::Result<bool> {
    conn.prepare("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1")?
        .exists([table])
}

fn columns(conn: &Connection, table: &str) -> rusqlite::Result<HashSet<String>> {
    let mut stmt = conn.prepare("SELECT name FROM pragma_table_info(?1)")?;
    let rows = stmt
        .query_map([table], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<HashSet<_>>>()?;
    Ok(rows)
}

/// Fields used from the `tool_data` JSON blob.
fn parse_tool_data(raw: &str) -> (Option<String>, i64) {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(raw) else {
        return (None, 0);
    };
    let sid = v
        .get("claude_session_id")
        .and_then(serde_json::Value::as_str)
        .and_then(procscan::as_uuid);
    let activity = v
        .get("last_activity_at")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(0);
    (sid, activity)
}

fn read_all(conn: &Connection) -> rusqlite::Result<std::result::Result<DeckData, String>> {
    if !table_exists(conn, "instances")? {
        return Ok(Err(
            "it has no `instances` table (not an agent-deck state.db?)".into(),
        ));
    }
    let cols = columns(conn, "instances")?;
    for required in ["id", "title", "project_path"] {
        if !cols.contains(required) {
            return Ok(Err(format!(
                "its `instances` table has no `{required}` column (unsupported agent-deck version)"
            )));
        }
    }
    let col = |name: &str, default: &str| {
        if cols.contains(name) {
            name.to_string()
        } else {
            default.to_string()
        }
    };
    let sql = format!(
        "SELECT id, title, project_path, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {}, {} FROM instances",
        col("group_path", "''"),
        col("sort_order", "0"),
        col("tool", "'shell'"),
        col("command", "''"),
        col("status", "''"),
        col("created_at", "0"),
        col("last_accessed", "0"),
        col("parent_session_id", "''"),
        col("account", "''"),
        col("archived_at", "0"),
        col("is_conductor", "0"),
        col("tool_data", "'{}'"),
    );
    let mut instances = Vec::new();
    {
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let (claude_session_id, last_activity_at) = parse_tool_data(&text(r.get(14)?));
            instances.push(DeckInstance {
                id: text(r.get(0)?),
                title: text(r.get(1)?),
                project_path: text(r.get(2)?),
                group_path: text(r.get(3)?),
                sort_order: int(r.get(4)?),
                tool: text(r.get(5)?),
                command: text(r.get(6)?),
                status: text(r.get(7)?),
                created_at: int(r.get(8)?),
                last_accessed: int(r.get(9)?),
                parent_id: text(r.get(10)?),
                account: text(r.get(11)?),
                archived_at: int(r.get(12)?),
                is_conductor: int(r.get(13)?) != 0,
                claude_session_id,
                last_activity_at,
            });
        }
    }
    let lcols = if table_exists(conn, "session_links")? {
        columns(conn, "session_links")?
    } else {
        Default::default()
    };
    // Optional table: used only with the columns it needs; the ordering
    // columns are optional too (agent-deck's schema drifts).
    if ["session_id", "native_id", "harness"]
        .iter()
        .all(|c| lcols.contains(*c))
    {
        let mut links: HashMap<String, String> = HashMap::new();
        let order: Vec<&str> = ["authoritative", "last_seen"]
            .into_iter()
            .filter(|c| lcols.contains(*c))
            .collect();
        let order = if order.is_empty() {
            String::new()
        } else {
            let keys: Vec<String> = order.iter().map(|c| format!("{c} DESC")).collect();
            format!(" ORDER BY {}", keys.join(", "))
        };
        let mut stmt = conn.prepare(&format!(
            "SELECT session_id, native_id FROM session_links WHERE harness = 'claude'{order}"
        ))?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let sid = text(r.get(0)?);
            if let Some(native) = procscan::as_uuid(&text(r.get(1)?)) {
                links.entry(sid).or_insert(native);
            }
        }
        for i in instances
            .iter_mut()
            .filter(|i| i.claude_session_id.is_none())
        {
            i.claude_session_id = links.get(&i.id).cloned();
        }
    }
    let mut groups = Vec::new();
    if table_exists(conn, "groups")? {
        let gcols = columns(conn, "groups")?;
        if gcols.contains("path") {
            let gcol = |name: &str, default: &str| {
                if gcols.contains(name) {
                    name.to_string()
                } else {
                    default.to_string()
                }
            };
            let sql = format!(
                "SELECT path, {}, {}, {} FROM groups",
                gcol("name", "path"),
                gcol("expanded", "1"),
                gcol("sort_order", "0")
            );
            let mut stmt = conn.prepare(&sql)?;
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                groups.push(DeckGroup {
                    path: text(r.get(0)?),
                    name: text(r.get(1)?),
                    expanded: int(r.get(2)?) != 0,
                    sort_order: int(r.get(3)?),
                });
            }
        }
    }
    let has_kv = table_exists(conn, "metadata")? && {
        let m = columns(conn, "metadata")?;
        m.contains("key") && m.contains("value")
    };
    let schema_version = if has_kv {
        conn.query_row(
            "SELECT value FROM metadata WHERE key = 'schema_version'",
            [],
            |r| r.get::<_, Value>(0),
        )
        .optional()?
        .map(text)
    } else {
        None
    };
    Ok(Ok(DeckData {
        schema_version,
        instances,
        groups,
    }))
}

/// Read agent-deck's database strictly read-only, in one read transaction.
/// A database that stays locked longer than `busy_timeout` is a clear error.
pub fn read_db(path: &Path, busy_timeout: Duration) -> Result<DeckData> {
    if !path.is_file() {
        return Err(Error::Invalid(format!(
            "agent-deck database not found at {} (use --from <agent-deck data dir or state.db> / --profile)",
            path.display()
        )));
    }
    let busy = |e: rusqlite::Error| -> Error {
        let locked = matches!(
            &e,
            rusqlite::Error::SqliteFailure(f, _)
                if matches!(f.code, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
        );
        if locked {
            Error::Invalid(format!(
                "agent-deck database {} stayed locked for more than {} ms (agent-deck is writing or \
                 migrating it); nothing was imported, try again in a moment",
                path.display(),
                busy_timeout.as_millis()
            ))
        } else {
            Error::Invalid(format!(
                "reading agent-deck database {}: {e}",
                path.display()
            ))
        }
    };
    // (no -wal/-shm files appear next to a cleanly closed source)
    let conn = crate::core::db::open_read_only_conn(path, busy_timeout).map_err(busy)?;
    // A read-only connection cannot checkpoint anyway; say so explicitly.
    conn.set_db_config(
        rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
        true,
    )
    .map_err(busy)?;
    // One deferred read transaction: every SELECT sees the same snapshot.
    let tx = conn.unchecked_transaction().map_err(busy)?;
    let data = read_all(&tx).map_err(busy)?;
    drop(tx);
    data.map_err(|m| Error::Invalid(format!("{}: {m}", path.display())))
}

/// agent-deck account profiles from its config.toml:
/// `[profiles.<name>.claude] config_dir = "..."` → name → config_dir.
pub fn parse_profiles(text: &str) -> std::result::Result<BTreeMap<String, Option<String>>, String> {
    let v: toml::Value = toml::from_str(text).map_err(|e| e.to_string())?;
    let mut out = BTreeMap::new();
    if let Some(profiles) = v.get("profiles").and_then(toml::Value::as_table) {
        for (name, p) in profiles {
            let dir = p
                .get("claude")
                .and_then(|c| c.get("config_dir"))
                .and_then(toml::Value::as_str)
                .map(str::to_string);
            out.insert(name.clone(), dir);
        }
    }
    Ok(out)
}

// ----- report ---------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    /// A new agent-swarm session was (or, in a dry run, would be) created.
    Imported,
    /// An earlier import was refreshed.
    Updated,
    /// Already imported; nothing to change.
    Unchanged,
    /// Not imported; see `reason`.
    Skipped,
}

/// One agent-deck session in the report.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Entry {
    pub source_id: String,
    pub source_title: String,
    pub source_tool: String,
    pub source_status: String,
    pub action: Action,
    /// agent-swarm title (new or existing).
    pub title: Option<String>,
    /// The title an earlier import gave it, when this run renamed it back
    /// to agent-deck's title (see the module docs).
    pub renamed_from: Option<String>,
    pub session_id: Option<String>,
    pub group: Option<String>,
    pub account: Option<String>,
    pub conversation: Option<String>,
    /// Whether `session start` will `claude --resume` the conversation.
    pub resumable: bool,
    pub parent_session_id: Option<String>,
    /// Why it was skipped / left alone.
    pub reason: Option<String>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Summary {
    pub total: usize,
    pub imported: usize,
    pub updated: usize,
    pub unchanged: usize,
    pub skipped: usize,
    /// Earlier imports renamed back to their agent-deck title (also counted
    /// as updated).
    pub renamed: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct ImportReport {
    pub source: String,
    pub source_schema: Option<String>,
    pub dry_run: bool,
    pub entries: Vec<Entry>,
    pub groups_created: Vec<String>,
    pub warnings: Vec<String>,
    /// `[accounts.<name>]` TOML for agent-deck profiles agent-swarm lacks.
    pub accounts_toml: Option<String>,
    pub summary: Summary,
}

// ----- planning ---------------------------------------------------------------

/// Options for [`import`].
#[derive(Debug, Clone)]
pub struct ImportOptions {
    /// agent-deck's `state.db` (opened read-only).
    pub db_path: PathBuf,
    /// agent-deck's `config.toml`, for account profiles (optional).
    pub config_path: Option<PathBuf>,
    pub dry_run: bool,
    pub include_archived: bool,
    pub busy_timeout: Duration,
}

/// Unix seconds (or ms) → ms; `None` for unset values.
pub fn to_ms(v: i64) -> Option<i64> {
    if v <= 0 {
        None
    } else if v < 100_000_000_000 {
        Some(v.saturating_mul(1000))
    } else {
        Some(v)
    }
}

/// A title agent-swarm accepts: control characters become spaces, trimmed,
/// at most [`TITLE_MAX`] characters. `None` when nothing is left.
pub fn clean_title(raw: &str) -> Option<String> {
    let s: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    Some(
        s.chars()
            .take(TITLE_MAX)
            .collect::<String>()
            .trim_end()
            .to_string(),
    )
}

/// `<base>-<first 4 alphanumerics of the id>` and `<base>-<first 8>`
/// (lowercase; only those the id is long enough for): the suffixed titles
/// [`assign_title`] tries first.
pub fn suffixed_titles(base: &str, source_id: &str) -> Vec<String> {
    let tag: String = source_id
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    [4, 8]
        .into_iter()
        .filter_map(|len| tag.get(..len).map(|t| format!("{base}-{t}")))
        .collect()
}

/// Deterministic disambiguation of a title taken in its group: `taken`
/// holds the titles of that group (see the module docs).
pub fn assign_title(base: &str, source_id: &str, taken: &HashSet<String>) -> String {
    if !taken.contains(base) {
        return base.to_string();
    }
    for candidate in suffixed_titles(base, source_id) {
        if !taken.contains(&candidate) {
            return candidate;
        }
    }
    let mut n = 2;
    loop {
        let candidate = format!("{base}-{n}");
        if !taken.contains(&candidate) {
            return candidate;
        }
        n += 1;
    }
}

/// agent-swarm group name for an agent-deck group path: the display names
/// along the path, joined with `/` (agent-swarm groups are flat; `/` is
/// visual nesting). `None` for no group or a name agent-swarm rejects.
pub fn group_name(path: &str, groups: &[DeckGroup]) -> Option<String> {
    let path = path.trim_matches('/');
    if path.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    let mut prefix = String::new();
    for seg in path.split('/') {
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(seg);
        let name = groups
            .iter()
            .find(|g| g.path == prefix)
            .map(|g| g.name.trim())
            .filter(|n| !n.is_empty())
            .unwrap_or(seg);
        parts.push(name.replace('/', "-"));
    }
    let name: String = parts
        .join("/")
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let name = name.trim().to_string();
    (!name.is_empty() && name.len() <= 100).then_some(name)
}

/// Find `<config_dir>/projects/*/<uuid>.jsonl` (Claude Code's transcript).
fn transcript_exists(
    config_dir: &Path,
    uuid: &str,
    cache: &mut HashMap<PathBuf, Vec<PathBuf>>,
) -> bool {
    let dirs = cache.entry(config_dir.to_path_buf()).or_insert_with(|| {
        std::fs::read_dir(config_dir.join("projects"))
            .map(|rd| {
                rd.flatten()
                    .map(|e| e.path())
                    .filter(|p| p.is_dir())
                    .collect()
            })
            .unwrap_or_default()
    });
    let file = format!("{uuid}.jsonl");
    dirs.iter().any(|d| d.join(&file).is_file())
}

/// Per-session facts that do not depend on agent-swarm's database.
#[derive(Debug, Clone)]
struct Draft {
    src: DeckInstance,
    skip: Option<String>,
    path: String,
    tool: Tool,
    group: Option<String>,
    account: Option<String>,
    conversation: Option<String>,
    resumable: bool,
    created_at: i64,
    last_activity_at: Option<i64>,
    archived_at: Option<i64>,
    notes: Vec<String>,
}

struct DraftCtx<'a> {
    config: &'a Config,
    home: Option<PathBuf>,
    groups: &'a [DeckGroup],
    profiles: &'a BTreeMap<String, Option<String>>,
    open: &'a HashMap<String, Vec<Holder>>,
    include_archived: bool,
    now: i64,
}

fn draft(
    c: &DraftCtx<'_>,
    src: &DeckInstance,
    cache: &mut HashMap<PathBuf, Vec<PathBuf>>,
) -> Draft {
    let mut d = Draft {
        src: src.clone(),
        skip: None,
        path: String::new(),
        tool: Tool::Shell,
        group: group_name(&src.group_path, c.groups),
        account: None,
        conversation: None,
        resumable: false,
        created_at: to_ms(src.created_at).unwrap_or(c.now),
        last_activity_at: to_ms(src.last_accessed.max(src.last_activity_at)),
        archived_at: to_ms(src.archived_at),
        notes: Vec::new(),
    };
    if d.archived_at.is_some() && !c.include_archived {
        d.skip = Some("archived in agent-deck (use --include-archived)".into());
        return d;
    }
    d.tool = match src.tool.trim() {
        "claude" => Tool::Claude,
        "shell" | "" => Tool::Shell,
        other if c.config.tools.contains_key(other) => Tool::Custom(other.to_string()),
        other => {
            d.skip = Some(format!(
                "tool '{other}' has no [tools.{other}] entry in agent-swarm's config"
            ));
            return d;
        }
    };
    let raw = util::expand_tilde(src.project_path.trim(), c.home.as_deref());
    match raw.canonicalize() {
        Ok(p) if p.is_dir() => d.path = p.to_string_lossy().into_owned(),
        _ => {
            d.skip = Some(format!(
                "working directory {} does not exist",
                raw.display()
            ));
            return d;
        }
    }
    if !src.group_path.trim().is_empty() && d.group.is_none() {
        d.notes
            .push("group name not usable in agent-swarm; imported ungrouped".into());
    }
    let cmd = src.command.trim();
    match &d.tool {
        Tool::Claude if !cmd.is_empty() && cmd != "claude" => d.notes.push(format!(
            "agent-deck command '{}' is not carried over ([tools.claude] is used)",
            truncate(cmd, 60)
        )),
        Tool::Shell if !cmd.is_empty() => d.notes.push(format!(
            "agent-deck ran '{}'; agent-swarm starts a plain shell",
            truncate(cmd, 60)
        )),
        _ => {}
    }
    if src.is_conductor {
        d.notes
            .push("agent-deck conductor (imported as a plain session)".into());
    }
    let account = src.account.trim();
    if !account.is_empty() && d.tool != Tool::Shell {
        if c.config.accounts.contains_key(account) {
            d.account = Some(account.to_string());
        } else if d.tool == Tool::Claude {
            d.notes.push(format!(
                "account '{account}' is not configured in agent-swarm; using the default Claude config dir"
            ));
        }
    }
    if d.tool == Tool::Claude {
        d.conversation = src.claude_session_id.clone();
        if let Some(conv) = d.conversation.clone() {
            let dir = d
                .account
                .as_deref()
                .and_then(|a| c.config.account_claude_dir(a, c.home.as_deref()))
                .or_else(|| c.home.as_ref().map(|h| h.join(".claude")));
            match dir {
                Some(dir) if transcript_exists(&dir, &conv, cache) => d.resumable = true,
                Some(dir) => {
                    let mut note = format!(
                        "no transcript for conversation {} under {}/projects; `session start` begins a new conversation",
                        short_id(&conv),
                        dir.display()
                    );
                    if !account.is_empty() {
                        if let Some(Some(deck_dir)) = c.profiles.get(account) {
                            note.push_str(&format!(
                                " (agent-deck's account '{account}' uses {deck_dir})"
                            ));
                        }
                    }
                    d.notes.push(note);
                }
                None => {
                    // No HOME: cannot check; trust agent-deck.
                    d.resumable = true;
                }
            }
            if let Some(holders) = c.open.get(&conv) {
                let pids: Vec<String> = holders.iter().map(|h| h.pid.to_string()).collect();
                d.notes.push(format!(
                    "conversation is open right now (pid {}); stop it there before `session start`",
                    pids.join(", ")
                ));
            }
        } else {
            d.notes.push(
                "no Claude conversation id; `session start` begins a new conversation".into(),
            );
        }
    }
    d
}

/// An earlier import of the same agent-deck session.
#[derive(Debug, Clone)]
struct Existing {
    id: String,
    title: String,
    group: Option<String>,
    launch_gen: i64,
    account: Option<String>,
    tool: Tool,
    tool_session_id: Option<String>,
    tool_resumable: bool,
    last_activity_at: Option<i64>,
}

fn existing_imports(conn: &Connection) -> Result<HashMap<String, Existing>> {
    let has = conn
        .prepare("SELECT 1 FROM pragma_table_info('sessions') WHERE name = 'imported_from'")?
        .exists([])?;
    if !has {
        return Ok(HashMap::new());
    }
    let mut stmt = conn.prepare(
        "SELECT imported_from, id, title, launch_gen, account, tool, tool_session_id, tool_resumable, \
         last_activity_at, group_name FROM sessions WHERE imported_from LIKE 'agent-deck:%'",
    )?;
    let rows = stmt
        .query_map([], |r| {
            let src: String = r.get(0)?;
            let tool: String = r.get(5)?;
            Ok((
                src.strip_prefix(SOURCE_PREFIX).unwrap_or(&src).to_string(),
                Existing {
                    id: r.get(1)?,
                    title: r.get(2)?,
                    group: r.get(9)?,
                    launch_gen: r.get(3)?,
                    account: r.get(4)?,
                    tool: Tool::from_stored(&tool),
                    tool_session_id: r.get(6)?,
                    tool_resumable: r.get(7)?,
                    last_activity_at: r.get(8)?,
                },
            ))
        })?
        .collect::<rusqlite::Result<HashMap<_, _>>>()?;
    Ok(rows)
}

/// Titles in use, per group (`None`: the ungrouped sessions).
type Taken = HashMap<Option<String>, HashSet<String>>;

fn all_titles(conn: &Connection) -> Result<Taken> {
    let mut stmt = conn.prepare("SELECT group_name, title FROM sessions")?;
    let rows = stmt
        .query_map([], |r| {
            Ok((r.get::<_, Option<String>>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut out = Taken::new();
    for (group, title) in rows {
        out.entry(group).or_default().insert(title);
    }
    Ok(out)
}

/// The title a session is imported under before disambiguation: agent-deck's
/// title, else its directory's name, else `session`.
fn base_title(d: &Draft) -> String {
    clean_title(&d.src.title).unwrap_or_else(|| {
        Path::new(&d.path)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .and_then(|n| clean_title(&n))
            .unwrap_or_else(|| "session".into())
    })
}

fn group_exists(conn: &Connection, name: &str) -> Result<bool> {
    Ok(conn
        .prepare_cached("SELECT 1 FROM groups WHERE name = ?1")?
        .exists([name])?)
}

/// Field changes for an earlier import that agent-swarm never started.
#[derive(Debug, Clone, Default)]
struct Refresh {
    account: Option<String>,
    conversation: Option<(Option<String>, bool)>,
    last_activity_at: Option<i64>,
}

/// An earlier import renamed back to its agent-deck title.
#[derive(Debug, Clone)]
struct Rename {
    id: String,
    group: Option<String>,
    from: String,
    to: String,
}

/// What will be written.
#[derive(Debug, Default)]
struct Plan {
    entries: Vec<Entry>,
    /// New sessions with their (optional) parent session id.
    inserts: Vec<(Session, Option<String>, String)>,
    refreshes: Vec<(String, Refresh)>,
    /// Applied before the inserts.
    renames: Vec<Rename>,
    /// Groups to create, in agent-deck order: (name, collapsed).
    groups: Vec<(String, bool)>,
}

fn plan(
    conn: &Connection,
    drafts: Vec<Draft>,
    deck_groups: &[DeckGroup],
    now: i64,
) -> Result<Plan> {
    let existing = existing_imports(conn)?;
    let mut taken = all_titles(conn)?;
    let mut out = Plan::default();

    // Titles go to the oldest session first (deterministic).
    let mut order: Vec<usize> = (0..drafts.len()).collect();
    order.sort_by(|a, b| {
        let (x, y) = (&drafts[*a].src, &drafts[*b].src);
        (x.created_at, &x.id).cmp(&(y.created_at, &y.id))
    });
    // Earlier imports first: one still carrying the suffix an older
    // importer added (titles were globally unique then) gets agent-deck's
    // title back when that is free in its group. Before new sessions are
    // titled, so those never take it from them.
    let mut renamed: HashMap<String, String> = HashMap::new();
    let mut kept: HashMap<String, String> = HashMap::new();
    for &i in &order {
        let d = &drafts[i];
        let Some(ex) = existing.get(&d.src.id) else {
            continue;
        };
        let base = base_title(d);
        if renamed.contains_key(&ex.id) || !suffixed_titles(&base, &d.src.id).contains(&ex.title) {
            continue;
        }
        let titles = taken.entry(ex.group.clone()).or_default();
        if titles.contains(&base) {
            kept.insert(ex.id.clone(), base);
            continue;
        }
        titles.remove(&ex.title);
        titles.insert(base.clone());
        renamed.insert(ex.id.clone(), base.clone());
        out.renames.push(Rename {
            id: ex.id.clone(),
            group: ex.group.clone(),
            from: ex.title.clone(),
            to: base,
        });
    }
    let mut titles: HashMap<usize, String> = HashMap::new();
    let mut new_ids: HashMap<String, String> = HashMap::new();
    for &i in &order {
        let d = &drafts[i];
        if d.skip.is_some() || existing.contains_key(&d.src.id) {
            continue;
        }
        let in_group = taken.entry(d.group.clone()).or_default();
        let t = assign_title(&base_title(d), &d.src.id, in_group);
        in_group.insert(t.clone());
        titles.insert(i, t);
        new_ids.insert(d.src.id.clone(), uuid::Uuid::new_v4().to_string());
    }
    let swarm_id = |src: &str| -> Option<String> {
        new_ids
            .get(src)
            .cloned()
            .or_else(|| existing.get(src).map(|e| e.id.clone()))
    };

    for (i, d) in drafts.into_iter().enumerate() {
        let mut e = Entry {
            source_id: d.src.id.clone(),
            source_title: d.src.title.clone(),
            source_tool: d.src.tool.clone(),
            source_status: d.src.status.clone(),
            action: Action::Skipped,
            title: None,
            renamed_from: None,
            session_id: None,
            group: d.group.clone(),
            account: d.account.clone(),
            conversation: d.conversation.clone(),
            resumable: d.resumable,
            parent_session_id: None,
            reason: None,
            notes: d.notes.clone(),
        };
        if let Some(ex) = existing.get(&d.src.id) {
            e.title = Some(ex.title.clone());
            e.session_id = Some(ex.id.clone());
            e.account = ex.account.clone();
            e.conversation = ex.tool_session_id.clone();
            e.resumable = ex.tool_resumable;
            // (an id several agent-deck rows share reports it once)
            let rename = renamed.remove(&ex.id);
            if ex.launch_gen > 0 {
                e.action = Action::Unchanged;
                e.reason = Some(if rename.is_some() {
                    "already imported and started in agent-swarm since; only its title was \
                     changed"
                        .into()
                } else {
                    "already imported and started in agent-swarm since; left alone".into()
                });
            } else if d.skip.is_some() {
                e.action = Action::Unchanged;
                e.reason = Some(format!(
                    "already imported; not refreshed ({})",
                    d.skip.as_deref().unwrap_or("")
                ));
            } else {
                let mut r = Refresh::default();
                let mut what = Vec::new();
                if ex.account.is_none() && d.account.is_some() {
                    r.account = d.account.clone();
                    what.push("account");
                }
                if ex.tool == Tool::Claude
                    && (ex.tool_session_id != d.conversation || ex.tool_resumable != d.resumable)
                    && d.conversation.is_some()
                {
                    r.conversation = Some((d.conversation.clone(), d.resumable));
                    what.push("conversation");
                }
                if d.last_activity_at
                    .is_some_and(|a| ex.last_activity_at.is_none_or(|b| a > b))
                {
                    r.last_activity_at = d.last_activity_at;
                    if what.is_empty() {
                        what.push("activity");
                    }
                }
                if r.account.is_some() || r.conversation.is_some() {
                    e.action = Action::Updated;
                    e.reason = Some(format!("refreshed {}", what.join(", ")));
                    if let Some(a) = &r.account {
                        e.account = Some(a.clone());
                    }
                    if let Some((c, res)) = &r.conversation {
                        e.conversation = c.clone();
                        e.resumable = *res;
                    }
                } else {
                    e.action = Action::Unchanged;
                    e.reason = Some(if r.last_activity_at.is_some() {
                        "already imported (activity time refreshed)".into()
                    } else {
                        "already imported".into()
                    });
                }
                if r.account.is_some() || r.conversation.is_some() || r.last_activity_at.is_some() {
                    out.refreshes.push((ex.id.clone(), r));
                }
            }
            if let Some(to) = rename {
                e.notes.insert(
                    0,
                    format!(
                        "renamed from '{}' (an earlier import's suffix) back to agent-deck's title",
                        ex.title
                    ),
                );
                e.renamed_from = Some(ex.title.clone());
                e.title = Some(to);
                if e.action == Action::Unchanged {
                    e.action = Action::Updated;
                }
            } else if let Some(base) = kept.get(&ex.id) {
                e.notes.push(format!(
                    "agent-deck's title '{base}' is taken in its group; kept '{}'",
                    ex.title
                ));
            }
            out.entries.push(e);
            continue;
        }
        if let Some(reason) = &d.skip {
            e.action = Action::Skipped;
            e.reason = Some(reason.clone());
            e.account = None;
            e.conversation = None;
            e.resumable = false;
            out.entries.push(e);
            continue;
        }
        let (Some(title), Some(id)) = (titles.get(&i).cloned(), new_ids.get(&d.src.id).cloned())
        else {
            continue;
        };
        match clean_title(&d.src.title) {
            None => e
                .notes
                .push(format!("no title in agent-deck; imported as '{title}'")),
            Some(t) if t != title => e.notes.push(format!(
                "title '{t}' is taken in its group; imported as '{title}'"
            )),
            Some(_) => {}
        }
        let parent = d.src.parent_id.trim();
        let parent_id = if parent.is_empty() || parent == d.src.id {
            None
        } else {
            let p = swarm_id(parent);
            if p.is_none() {
                e.notes.push(format!(
                    "parent {parent} is not imported; imported without a parent"
                ));
            }
            p
        };
        let s = Session {
            tmux_session: tmux_name_for(&id),
            id: id.clone(),
            title: title.clone(),
            path: d.path.clone(),
            group: d.group.clone(),
            tool: d.tool.clone(),
            account: d.account.clone(),
            status: Status::Stopped,
            status_source: StatusSource::System,
            status_detail: Some("imported from agent-deck".into()),
            status_updated_at: now,
            status_rev: 0,
            tool_session_id: d.conversation.clone(),
            tool_resumable: d.resumable,
            parent_id: None,
            created_at: d.created_at,
            last_activity_at: d.last_activity_at,
            archived_at: d.archived_at,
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
        };
        e.action = Action::Imported;
        e.title = Some(title);
        e.session_id = Some(id);
        e.parent_session_id = parent_id.clone();
        if d.archived_at.is_some() {
            e.notes.push("archived (as in agent-deck)".into());
        }
        out.inserts.push((s, parent_id, d.src.id.clone()));
        out.entries.push(e);
    }

    // Groups the new sessions need, in agent-deck's order.
    let mut needed: BTreeSet<String> = BTreeSet::new();
    for (s, _, _) in &out.inserts {
        if let Some(g) = &s.group {
            if !group_exists(conn, g)? {
                needed.insert(g.clone());
            }
        }
    }
    let mut ordered: Vec<&DeckGroup> = deck_groups.iter().collect();
    ordered.sort_by(|a, b| (a.sort_order, &a.path).cmp(&(b.sort_order, &b.path)));
    for g in ordered {
        if let Some(name) = group_name(&g.path, deck_groups) {
            if needed.remove(&name) {
                out.groups.push((name, !g.expanded));
            }
        }
    }
    out.groups.extend(needed.into_iter().map(|n| (n, false)));
    Ok(out)
}

fn apply(tx: &Transaction<'_>, p: &Plan, now: i64) -> Result<()> {
    for (name, collapsed) in &p.groups {
        tx.execute(
            "INSERT INTO groups(name, sort_order, collapsed, created_at) \
             VALUES (?1, (SELECT COALESCE(MAX(sort_order), 0) + 1 FROM groups), ?2, ?3) \
             ON CONFLICT(name) DO NOTHING",
            params![name, collapsed, now],
        )?;
    }
    // (planned in this same write transaction: the checks below are a
    // safety net, never expected to fire)
    let appeared = |title: &str| {
        Error::Invalid(format!(
            "a session titled '{title}' appeared during the import; nothing was imported, run it again"
        ))
    };
    for r in &p.renames {
        if title_holder_tx(tx, r.group.as_deref(), &r.to)?.is_some() {
            return Err(appeared(&r.to));
        }
        tx.execute(
            "UPDATE sessions SET title = ?3 WHERE id = ?1 AND title = ?2",
            params![r.id, r.from, r.to],
        )?;
        insert_event_tx(
            tx,
            Some(&r.id),
            "import-rename",
            Some(&format!("{} -> {}", r.from, r.to)),
            now,
        )?;
    }
    for (s, _, src) in &p.inserts {
        if title_holder_tx(tx, s.group.as_deref(), &s.title)?.is_some() {
            return Err(appeared(&s.title));
        }
        insert_session_tx(tx, s)?;
        tx.execute(
            "UPDATE sessions SET imported_from = ?2 WHERE id = ?1",
            params![s.id, format!("{SOURCE_PREFIX}{src}")],
        )?;
        insert_event_tx(
            tx,
            Some(&s.id),
            "imported",
            Some(&format!("{SOURCE_PREFIX}{src}")),
            now,
        )?;
    }
    for (s, parent, _) in &p.inserts {
        if let Some(pid) = parent {
            tx.execute(
                "UPDATE sessions SET parent_id = ?2 WHERE id = ?1",
                params![s.id, pid],
            )?;
        }
    }
    for (id, r) in &p.refreshes {
        if let Some(a) = &r.account {
            tx.execute(
                "UPDATE sessions SET account = ?2 WHERE id = ?1 AND account IS NULL",
                params![id, a],
            )?;
        }
        if let Some((conv, resumable)) = &r.conversation {
            tx.execute(
                "UPDATE sessions SET tool_session_id = ?2, tool_resumable = ?3 \
                 WHERE id = ?1 AND launch_gen = 0",
                params![id, conv, resumable],
            )?;
        }
        if let Some(a) = r.last_activity_at {
            tx.execute(
                "UPDATE sessions SET last_activity_at = ?2 WHERE id = ?1 \
                 AND (last_activity_at IS NULL OR last_activity_at < ?2)",
                params![id, a],
            )?;
        }
        if r.account.is_some() || r.conversation.is_some() {
            insert_event_tx(tx, Some(id), "import-refresh", None, now)?;
        }
    }
    Ok(())
}

/// `[accounts.<name>]` TOML for agent-deck profiles that agent-swarm's
/// config does not define yet (never written anywhere; printed for the user).
pub fn accounts_toml(
    profiles: &BTreeMap<String, Option<String>>,
    config: &Config,
) -> Option<String> {
    let mut out = String::new();
    for (name, dir) in profiles {
        if config.accounts.contains_key(name) {
            continue;
        }
        let valid = !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
        let pfx = if valid {
            ""
        } else {
            "# (rename: only letters, digits, '-' and '_' are allowed) "
        };
        // An unusable name is shown quoted (escaped), so a newline or `]`
        // in it cannot break out of the comment.
        let shown = if valid {
            name.clone()
        } else {
            format!("{name:?}")
        };
        out.push_str(&format!("{pfx}[accounts.{shown}]\n"));
        match dir {
            Some(d) => out.push_str(&format!(
                "{pfx}claude_config_dir = {}\n",
                toml::Value::String(d.clone())
            )),
            None => out.push_str("# (agent-deck sets no claude config_dir for this profile)\n"),
        }
    }
    (!out.is_empty()).then_some(out)
}

/// Import agent-deck sessions into `ctx` (see the module docs). With
/// `dry_run` the agent-swarm database is only read (`ctx` may be read-only).
pub fn import(ctx: &Context, opts: &ImportOptions) -> Result<ImportReport> {
    let data = read_db(&opts.db_path, opts.busy_timeout)?;
    let profiles = match &opts.config_path {
        Some(p) if p.is_file() => {
            let text = std::fs::read_to_string(p)
                .map_err(|e| Error::io(format!("reading {}", p.display()), e))?;
            parse_profiles(&text).map_err(|m| Error::Config {
                path: p.clone(),
                message: m,
            })?
        }
        _ => BTreeMap::new(),
    };
    let open = procscan::open_conversations();
    let now = now_ms();
    let c2 = DraftCtx {
        config: &ctx.config,
        home: util::home_dir(),
        groups: &data.groups,
        profiles: &profiles,
        open: &open,
        include_archived: opts.include_archived,
        now,
    };
    // agent-deck's display order: group order, then position, then age.
    let group_rank: HashMap<&str, i64> = data
        .groups
        .iter()
        .map(|g| (g.path.as_str(), g.sort_order))
        .collect();
    let mut instances: Vec<&DeckInstance> = data.instances.iter().collect();
    instances.sort_by_cached_key(|i| {
        (
            group_rank
                .get(i.group_path.as_str())
                .copied()
                .unwrap_or(i64::MAX),
            i.group_path.clone(),
            i.sort_order,
            i.created_at,
            i.id.clone(),
        )
    });
    let mut cache = HashMap::new();
    let mut drafts: Vec<Draft> = instances
        .iter()
        .map(|i| draft(&c2, i, &mut cache))
        .collect();
    // The source id is the import's provenance (what makes running it again
    // idempotent): a row without one, or with one several rows share, is
    // skipped instead of failing the whole import.
    let mut uses: HashMap<String, usize> = HashMap::new();
    for d in &drafts {
        *uses.entry(d.src.id.trim().to_string()).or_default() += 1;
    }
    for d in &mut drafts {
        let id = d.src.id.trim();
        let n = uses.get(id).copied().unwrap_or(0);
        if id.is_empty() {
            d.skip = Some("it has no id in agent-deck".into());
        } else if n > 1 {
            d.skip = Some(format!(
                "its id {id} is shared by {n} agent-deck rows; none of them is imported"
            ));
        }
    }

    let plan = if opts.dry_run {
        plan(ctx.db.conn(), drafts, &data.groups, now)?
    } else {
        ctx.db.write(|tx| {
            let p = plan(tx, drafts, &data.groups, now)?;
            apply(tx, &p, now)?;
            Ok(p)
        })?
    };

    let mut warnings = Vec::new();
    let mut unmapped: BTreeMap<String, usize> = BTreeMap::new();
    for i in data.instances.iter().filter(|i| i.tool.trim() == "claude") {
        let a = i.account.trim();
        if !a.is_empty() && !ctx.config.accounts.contains_key(a) {
            *unmapped.entry(a.to_string()).or_default() += 1;
        }
    }
    for (a, n) in &unmapped {
        warnings.push(format!(
            "account '{a}' ({n} claude sessions) is not configured in agent-swarm: those sessions use the \
             default Claude config dir, where their conversations may not exist; add [accounts.{a}] \
             (suggestion below) and run the import again"
        ));
    }
    for (name, dir) in &profiles {
        if let (Some(deck), Some(swarm)) = (
            dir.as_deref(),
            ctx.config
                .accounts
                .get(name)
                .and_then(|a| a.claude_config_dir.as_deref()),
        ) {
            let home = util::home_dir();
            if util::expand_tilde(deck, home.as_deref())
                != util::expand_tilde(swarm, home.as_deref())
            {
                warnings.push(format!(
                    "account '{name}': agent-deck uses {deck} but agent-swarm uses {swarm}; conversations \
                     are looked up in agent-swarm's directory"
                ));
            }
        }
    }
    let open_count = plan
        .entries
        .iter()
        .filter(|e| e.action != Action::Skipped)
        .filter(|e| {
            e.conversation
                .as_ref()
                .is_some_and(|c| open.contains_key(c))
        })
        .count();
    if open_count > 0 {
        warnings.push(format!(
            "{open_count} imported conversation(s) are open in running processes (agent-deck): stop them \
             there before `agent-swarm session start` (which refuses until then); the same Claude \
             conversation must never run in two places"
        ));
    }

    let mut summary = Summary {
        total: plan.entries.len(),
        renamed: plan.renames.len(),
        ..Summary::default()
    };
    for e in &plan.entries {
        match e.action {
            Action::Imported => summary.imported += 1,
            Action::Updated => summary.updated += 1,
            Action::Unchanged => summary.unchanged += 1,
            Action::Skipped => summary.skipped += 1,
        }
    }
    if !opts.dry_run {
        log::info!(
            "agent-deck import from {}: {} imported, {} updated ({} renamed back), {} unchanged, \
             {} skipped",
            opts.db_path.display(),
            summary.imported,
            summary.updated,
            summary.renamed,
            summary.unchanged,
            summary.skipped
        );
    }
    Ok(ImportReport {
        source: opts.db_path.to_string_lossy().into_owned(),
        source_schema: data.schema_version,
        dry_run: opts.dry_run,
        entries: plan.entries,
        groups_created: plan.groups.into_iter().map(|(n, _)| n).collect(),
        warnings,
        accounts_toml: accounts_toml(&profiles, &ctx.config),
        summary,
    })
}

/// Number of sessions imported from agent-deck (for `doctor`).
pub fn imported_count(conn: &Connection) -> Result<i64> {
    let has = conn
        .prepare("SELECT 1 FROM pragma_table_info('sessions') WHERE name = 'imported_from'")?
        .exists([])?;
    if !has {
        return Ok(0);
    }
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM sessions WHERE imported_from LIKE 'agent-deck:%'",
        [],
        |r| r.get(0),
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locations() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(kk, _)| *kk == k)
                    .map(|(_, v)| v.to_string())
            }
        };
        assert_eq!(
            default_data_dir(env(&[("HOME", "/h")])),
            Some(PathBuf::from("/h/.local/share/agent-deck"))
        );
        assert_eq!(
            default_data_dir(env(&[("HOME", "/h"), ("XDG_DATA_HOME", "/x")])),
            Some(PathBuf::from("/x/agent-deck"))
        );
        assert_eq!(
            default_config_file(env(&[("HOME", "/h"), ("XDG_CONFIG_HOME", "rel")])),
            Some(PathBuf::from("/h/.config/agent-deck/config.toml"))
        );
        assert_eq!(default_data_dir(env(&[])), None);
        assert_eq!(
            resolve_db_path(Path::new("/nonexistent/deck"), "work"),
            PathBuf::from("/nonexistent/deck/profiles/work/state.db")
        );
    }

    #[test]
    fn times_titles_and_groups() {
        assert_eq!(to_ms(0), None);
        assert_eq!(to_ms(-5), None);
        assert_eq!(to_ms(1_800_000_123), Some(1_800_000_123_000));
        assert_eq!(to_ms(1_800_000_123_456), Some(1_800_000_123_456));
        assert_eq!(clean_title("  a\tb\n "), Some("a b".into()));
        assert_eq!(clean_title(" \n"), None);
        assert_eq!(
            clean_title(&"x".repeat(500)).map(|t| t.len()),
            Some(TITLE_MAX)
        );

        let mut taken: HashSet<String> = ["shell".to_string()].into_iter().collect();
        assert_eq!(assign_title("api", "1a2bc3d4-1794", &taken), "api");
        assert_eq!(assign_title("shell", "1A2BC3D4-1794", &taken), "shell-1a2b");
        taken.insert("shell-1a2b".into());
        assert_eq!(
            assign_title("shell", "1a2bc3d4-1794", &taken),
            "shell-1a2bc3d4"
        );
        taken.insert("shell-1a2bc3d4".into());
        assert_eq!(assign_title("shell", "1a2bc3d4-1794", &taken), "shell-2");
        assert_eq!(assign_title("shell", "-", &taken), "shell-2");
        // the forms a re-import recognises (and renames back)
        assert_eq!(
            suffixed_titles("shell", "1A2B-c3d4-1794"),
            vec!["shell-1a2b", "shell-1a2bc3d4"]
        );
        assert_eq!(suffixed_titles("shell", "ab-cd-e"), vec!["shell-abcd"]);
        assert!(suffixed_titles("shell", "abc").is_empty());

        let groups = vec![
            DeckGroup {
                path: "work".into(),
                name: "Work".into(),
                expanded: true,
                sort_order: 1,
            },
            DeckGroup {
                path: "work/api".into(),
                name: "API v2".into(),
                expanded: false,
                sort_order: 2,
            },
            DeckGroup {
                path: "my-sessions".into(),
                name: "My Sessions".into(),
                expanded: true,
                sort_order: 0,
            },
        ];
        assert_eq!(group_name("", &groups), None);
        assert_eq!(
            group_name("my-sessions", &groups).as_deref(),
            Some("My Sessions")
        );
        assert_eq!(
            group_name("work/api", &groups).as_deref(),
            Some("Work/API v2")
        );
        assert_eq!(group_name("other/x", &groups).as_deref(), Some("other/x"));
        assert_eq!(group_name(&"g".repeat(150), &groups), None);
    }

    #[test]
    fn tool_data_and_profiles() {
        let (sid, act) = parse_tool_data(
            r#"{"claude_session_id":"0A1B2C3D-1111-4222-8333-444455556666","last_activity_at":1800000123,"x":[1]}"#,
        );
        assert_eq!(sid.as_deref(), Some("0a1b2c3d-1111-4222-8333-444455556666"));
        assert_eq!(act, 1_800_000_123);
        assert_eq!(parse_tool_data("{}"), (None, 0));
        assert_eq!(parse_tool_data("not json"), (None, 0));
        assert_eq!(
            parse_tool_data(r#"{"claude_session_id":"nope"}"#),
            (None, 0)
        );

        let p = parse_profiles(
            "default_tool = \"claude\"\n[claude]\ndangerous_mode = false\n\
             [profiles.personal.claude]\nconfig_dir = \"~/.claude\"\n\
             [profiles.work.claude]\nconfig_dir = \"~/.claude-work\"\n[profiles.bare]\nx = 1\n",
        )
        .unwrap();
        assert_eq!(p.len(), 3);
        assert_eq!(p["work"].as_deref(), Some("~/.claude-work"));
        assert_eq!(p["bare"], None);
        assert!(parse_profiles("[[[").is_err());

        let mut cfg = Config::default();
        cfg.accounts.insert("personal".into(), Default::default());
        let t = accounts_toml(&p, &cfg).unwrap();
        assert!(
            t.contains("[accounts.work]\nclaude_config_dir = \"~/.claude-work\"\n"),
            "{t}"
        );
        assert!(!t.contains("[accounts.personal]"), "{t}");
        assert!(t.contains("[accounts.bare]"), "{t}");
        // the suggestion parses as agent-swarm config
        let parsed = Config::parse(&t).unwrap();
        assert_eq!(
            parsed.accounts["work"].claude_config_dir.as_deref(),
            Some("~/.claude-work")
        );
        let odd: BTreeMap<String, Option<String>> =
            [("my profile".to_string(), Some("/x".to_string()))]
                .into_iter()
                .collect();
        let t = accounts_toml(&odd, &cfg).unwrap();
        assert!(t.lines().all(|l| l.starts_with('#')), "{t}");
    }
}
