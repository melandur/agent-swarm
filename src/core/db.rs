//! SQLite store.
//!
//! * WAL journal, `synchronous=NORMAL`, `busy_timeout=5s`, foreign keys on.
//! * Schema versioned with `PRAGMA user_version`; migrations run inside a
//!   `BEGIN IMMEDIATE` transaction so concurrent openers never race.
//! * Every write goes through [`Db::write`] (a short `BEGIN IMMEDIATE`
//!   transaction), which avoids the `SQLITE_BUSY_SNAPSHOT` upgrade failures a
//!   deferred read-then-write transaction can hit under WAL.
//!
//! Many processes (CLI, hooks, TUI) use the database at the same time; each
//! opens its own connection.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Row, Transaction, TransactionBehavior, params,
};

use crate::core::death::{Cause, DeathRecord, Verdict};
use crate::core::error::{Error, Result};
use crate::core::model::{Group, InboxItem, Session, Status, StatusSource, Tool};
use crate::core::perf;

/// Ordered list of migrations; index + 1 is the schema version.
const MIGRATIONS: &[&str] = &[
    // v1: initial schema
    r#"
    CREATE TABLE groups (
        name        TEXT PRIMARY KEY,
        sort_order  INTEGER NOT NULL DEFAULT 0,
        collapsed   INTEGER NOT NULL DEFAULT 0,
        created_at  INTEGER NOT NULL
    );
    CREATE TABLE sessions (
        id                TEXT PRIMARY KEY,
        title             TEXT NOT NULL,
        path              TEXT NOT NULL,
        group_name        TEXT REFERENCES groups(name) ON UPDATE CASCADE ON DELETE SET NULL,
        tool              TEXT NOT NULL,
        account           TEXT,
        status            TEXT NOT NULL,
        status_source     TEXT NOT NULL,
        status_detail     TEXT,
        status_updated_at INTEGER NOT NULL,
        status_rev        INTEGER NOT NULL DEFAULT 0,
        tmux_session      TEXT NOT NULL UNIQUE,
        tool_session_id   TEXT,
        tool_resumable    INTEGER NOT NULL DEFAULT 0,
        parent_id         TEXT REFERENCES sessions(id) ON DELETE SET NULL,
        created_at        INTEGER NOT NULL,
        last_activity_at  INTEGER,
        archived_at       INTEGER,
        launch_gen        INTEGER NOT NULL DEFAULT 0
    );
    CREATE INDEX sessions_parent ON sessions(parent_id);
    CREATE INDEX sessions_group ON sessions(group_name);
    CREATE TABLE inbox (
        id              INTEGER PRIMARY KEY AUTOINCREMENT,
        session_id      TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
        from_session_id TEXT,
        kind            TEXT NOT NULL,
        body            TEXT NOT NULL,
        created_at      INTEGER NOT NULL
    );
    CREATE INDEX inbox_session ON inbox(session_id, id);
    CREATE TABLE events (
        id          INTEGER PRIMARY KEY AUTOINCREMENT,
        session_id  TEXT,
        kind        TEXT NOT NULL,
        detail      TEXT,
        created_at  INTEGER NOT NULL
    );
    CREATE INDEX events_session ON events(session_id, id);
    CREATE TABLE metrics (
        name        TEXT PRIMARY KEY,
        count       INTEGER NOT NULL,
        total_us    INTEGER NOT NULL,
        max_us      INTEGER NOT NULL,
        last_us     INTEGER NOT NULL,
        ewma_us     REAL NOT NULL,
        updated_at  INTEGER NOT NULL
    );
    CREATE TABLE meta (
        key   TEXT PRIMARY KEY,
        value TEXT NOT NULL
    );
    "#,
    // v2: titles are unique (enforced by the database, so concurrent adds
    // cannot race). Rows duplicated by the old check-then-insert race get
    // their id appended first. Import provenance (`imported_from`, e.g.
    // `agent-deck:<id>`) makes imports idempotent. Inbox items get a one-line
    // `notice` and a `woke_at` claim used by `[inbox] wake_parents`.
    r#"
    UPDATE sessions SET title = title || ' [' || id || ']'
     WHERE rowid NOT IN (SELECT MIN(rowid) FROM sessions GROUP BY title);
    CREATE UNIQUE INDEX sessions_title ON sessions(title);
    ALTER TABLE sessions ADD COLUMN imported_from TEXT;
    CREATE UNIQUE INDEX sessions_imported_from ON sessions(imported_from)
        WHERE imported_from IS NOT NULL;
    ALTER TABLE inbox ADD COLUMN notice TEXT;
    ALTER TABLE inbox ADD COLUMN woke_at INTEGER;
    "#,
    // v3: death records and recovery. `desired_running` says whether a
    // session is meant to be running (for `recover`); `ended_gen` is the
    // launch generation whose end has been recorded (a launch is open while
    // launch_gen > ended_gen); `started_at` and the `launch_*` facts are
    // what a death is classified against. Existing rows: a live status
    // means the launch is open and the session was meant to be running;
    // every other row's launch is closed. Nothing is dropped or rewritten.
    r#"
    ALTER TABLE sessions ADD COLUMN desired_running INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE sessions ADD COLUMN ended_gen INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE sessions ADD COLUMN started_at INTEGER;
    ALTER TABLE sessions ADD COLUMN launch_boot_id TEXT;
    ALTER TABLE sessions ADD COLUMN launch_server_start INTEGER;
    ALTER TABLE sessions ADD COLUMN launch_unit TEXT;
    ALTER TABLE sessions ADD COLUMN launch_server_unit TEXT;
    UPDATE sessions
       SET desired_running = 1, ended_gen = launch_gen - 1
     WHERE status IN ('starting', 'running', 'waiting', 'idle') AND archived_at IS NULL;
    UPDATE sessions
       SET ended_gen = launch_gen
     WHERE NOT (status IN ('starting', 'running', 'waiting', 'idle') AND archived_at IS NULL);
    CREATE TABLE session_deaths (
        id           INTEGER PRIMARY KEY AUTOINCREMENT,
        session_id   TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
        launch_gen   INTEGER NOT NULL,
        cause        TEXT NOT NULL,
        exit_status  INTEGER,
        exit_signal  INTEGER,
        started_at   INTEGER,
        died_at      INTEGER,
        detected_at  INTEGER NOT NULL,
        uptime_ms    INTEGER,
        fast         INTEGER NOT NULL DEFAULT 0,
        summary      TEXT NOT NULL,
        tail         TEXT,
        unit         TEXT,
        server_unit  TEXT
    );
    CREATE INDEX session_deaths_session ON session_deaths(session_id, id);
    CREATE INDEX session_deaths_detected ON session_deaths(detected_at);
    "#,
    // v4: the launch's own pane. `launch_pane_id` (`%N` from `new-session
    // -P`) is where text is typed (never another pane the user split off);
    // `launch_pane_pid` and `launch_pane_start` (its start time in clock
    // ticks since boot, against pid reuse) tell a session whose tmux server
    // cannot be reached from here apart from one that really ended. Existing
    // rows keep NULL (unknown) until their next launch.
    r#"
    ALTER TABLE sessions ADD COLUMN launch_pane_id TEXT;
    ALTER TABLE sessions ADD COLUMN launch_pane_pid INTEGER;
    ALTER TABLE sessions ADD COLUMN launch_pane_start INTEGER;
    "#,
    // v5: titles are unique within a group, not globally (agent-deck has a
    // `shell` in many groups); "no group" counts as one group. Every v4
    // store satisfies the new index (its titles were globally unique), so
    // no row is touched.
    r#"
    DROP INDEX IF EXISTS sessions_title;
    CREATE UNIQUE INDEX IF NOT EXISTS sessions_group_title
        ON sessions(COALESCE(group_name, ''), title);
    "#,
    // v6: forks. `fork_from` is the Claude conversation a fork's next start
    // forks (`claude --resume <id> --fork-session`), set until the fork has
    // learned its own conversation id. A column of the session row, so the
    // hook that learns the id swaps it into `tool_session_id` in the same
    // single-row update, and every start reads it with the row. Existing
    // rows get NULL (no fork pending): nothing else changes.
    r#"
    ALTER TABLE sessions ADD COLUMN fork_from TEXT;
    "#,
];

/// Longest session title, in characters.
pub const MAX_TITLE_CHARS: usize = 200;

/// `base` followed by `suffix`, `base` shortened (by characters) so the
/// result has at most `max` characters.
pub fn with_suffix(base: &str, suffix: &str, max: usize) -> String {
    let keep = max.saturating_sub(suffix.chars().count());
    let mut out: String = base.chars().take(keep).collect();
    out.push_str(suffix);
    out
}

/// Current schema version understood by this binary.
pub const SCHEMA_VERSION: i64 = MIGRATIONS.len() as i64;

/// Session columns of every schema version.
const SESSION_COLS_V1: &str = "id, title, path, group_name, tool, account, status, status_source, \
     status_detail, status_updated_at, status_rev, tmux_session, tool_session_id, tool_resumable, \
     parent_id, created_at, last_activity_at, archived_at, launch_gen";

/// What a read-only open of an older database selects instead of the v3
/// columns (desired_running, ended_gen, started_at, launch_boot_id,
/// launch_server_start, launch_unit, launch_server_unit): the same values
/// the v3 migration would compute.
const SESSION_COLS_V3_COMPAT: &str = "(status IN ('starting','running','waiting','idle') AND archived_at IS NULL), \
     CASE WHEN status IN ('starting','running','waiting','idle') AND archived_at IS NULL \
     THEN launch_gen - 1 ELSE launch_gen END, NULL, NULL, NULL, NULL, NULL";

/// The v3 columns.
const SESSION_COLS_V3: &str = "desired_running, ended_gen, started_at, launch_boot_id, \
     launch_server_start, launch_unit, launch_server_unit";

/// What a read-only open of a database older than v4 selects instead of the
/// v4 columns (launch_pane_id, launch_pane_pid, launch_pane_start).
const SESSION_COLS_V4_COMPAT: &str = "NULL, NULL, NULL";

/// The v4 columns.
const SESSION_COLS_V4: &str = "launch_pane_id, launch_pane_pid, launch_pane_start";

/// What a read-only open of a database older than v6 selects instead of the
/// v6 column (fork_from): no fork pending.
const SESSION_COLS_V6_COMPAT: &str = "NULL";

const SESSION_COLS: &str = "id, title, path, group_name, tool, account, status, status_source, \
     status_detail, status_updated_at, status_rev, tmux_session, tool_session_id, tool_resumable, \
     parent_id, created_at, last_activity_at, archived_at, launch_gen, desired_running, ended_gen, \
     started_at, launch_boot_id, launch_server_start, launch_unit, launch_server_unit, \
     launch_pane_id, launch_pane_pid, launch_pane_start, fork_from";

const DEATH_COLS: &str = "id, session_id, launch_gen, cause, exit_status, exit_signal, started_at, \
     died_at, detected_at, uptime_ms, fast, summary, tail, unit, server_unit";

/// Death columns without the (large) tail.
const DEATH_COLS_NO_TAIL: &str = "id, session_id, launch_gen, cause, exit_status, exit_signal, \
     started_at, died_at, detected_at, uptime_ms, fast, summary, NULL, unit, server_unit";

/// One persisted metric aggregate.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct MetricRow {
    pub name: String,
    pub count: i64,
    pub total_us: i64,
    pub max_us: i64,
    pub last_us: i64,
    pub ewma_us: f64,
    pub updated_at: i64,
}

/// One row of the event log.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct EventRow {
    pub id: i64,
    pub session_id: Option<String>,
    pub kind: String,
    pub detail: Option<String>,
    pub created_at: i64,
}

/// An inbox item that has not been typed into its recipient's pane yet
/// (see [`crate::core::status::wake_parents`]).
#[derive(Debug, Clone, PartialEq)]
pub struct PendingWake {
    pub id: i64,
    /// Recipient (parent) session.
    pub session_id: String,
    /// Sender (child) session.
    pub from_session_id: String,
    pub kind: String,
    pub body: String,
    /// One-line summary stored with the item (`done status=ok summary=...`).
    pub notice: Option<String>,
    pub created_at: i64,
}

/// An open database connection.
#[derive(Debug)]
pub struct Db {
    conn: Connection,
    path: PathBuf,
    /// Select list for session rows (older schemas, read-only, substitute
    /// computed values for missing columns).
    cols: String,
    /// Schema version at open (after migrating, for writable opens).
    schema: i64,
    /// A read-only connection to a cleanly closed WAL store: remove the
    /// `-wal`/`-shm` files it leaves behind when it is dropped.
    tidy_on_drop: bool,
}

impl Drop for Db {
    fn drop(&mut self) {
        if !self.tidy_on_drop {
            return;
        }
        // Close this (read-only) connection first, then clean up.
        let Ok(placeholder) = Connection::open_in_memory() else {
            return;
        };
        drop(std::mem::replace(&mut self.conn, placeholder));
        tidy_side_files(&self.path);
    }
}

/// How long a connection waits for another one's lock.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Switch to WAL (a no-op when it already is). Changing the journal mode
/// needs an exclusive lock and SQLite does not call the busy handler for
/// it: when many processes open a fresh store at once, all but one get
/// SQLITE_BUSY. Retried with backoff for up to [`BUSY_TIMEOUT`].
fn set_wal(conn: &Connection) -> Result<()> {
    let mode: String = conn.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
    if mode.eq_ignore_ascii_case("wal") {
        return Ok(());
    }
    let deadline = Instant::now() + BUSY_TIMEOUT;
    let mut pause = Duration::from_millis(1);
    loop {
        // journal_mode returns a row; query it instead of execute.
        match conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get::<_, String>(0)) {
            Ok(_) => return Ok(()),
            Err(rusqlite::Error::SqliteFailure(f, _))
                if matches!(
                    f.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                ) && Instant::now() < deadline =>
            {
                std::thread::sleep(pause);
                pause = (pause * 2).min(Duration::from_millis(50));
            }
            Err(e) => return Err(e.into()),
        }
    }
}

/// `path` with `suffix` appended (`-wal`, `-shm`, `-journal`).
fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut p = path.as_os_str().to_owned();
    p.push(suffix);
    PathBuf::from(p)
}

/// A `file:` URI for `path` (every byte outside the unreserved set and `/`
/// percent-encoded), with `query`.
fn file_uri(path: &Path, query: &str) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut s = String::from("file:");
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) {
            s.push(char::from(b));
        } else {
            s.push_str(&format!("%{b:02X}"));
        }
    }
    s.push('?');
    s.push_str(query);
    s
}

/// Whether the database file's header says WAL mode (file format
/// read/write versions 2).
fn is_wal_file(path: &Path) -> bool {
    use std::io::Read;
    let mut h = [0u8; 20];
    std::fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut h))
        .is_ok_and(|()| h.starts_with(b"SQLite format 3\0") && h[18] == 2 && h[19] == 2)
}

/// Whether a cleanly closed WAL-mode database: SQLite would create
/// `-wal`/`-shm` files next to it even for a read-only connection, and
/// leave them behind (only the last connection that can write deletes
/// them). In WAL mode every connection keeps the `-wal` file open, so
/// without one nobody has the database open.
fn closed_wal(path: &Path) -> bool {
    is_wal_file(path) && !sibling(path, "-wal").exists() && !sibling(path, "-shm").exists()
}

/// Open an existing SQLite database strictly read-only (`query_only`),
/// `immutable` when `immutable`.
fn read_only_conn(path: &Path, busy: Duration, immutable: bool) -> rusqlite::Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = if immutable {
        Connection::open_with_flags(
            file_uri(path, "immutable=1"),
            flags | OpenFlags::SQLITE_OPEN_URI,
        )?
    } else {
        Connection::open_with_flags(path, flags)?
    };
    conn.busy_timeout(busy)?;
    conn.execute_batch("PRAGMA query_only=ON;")?;
    Ok(conn)
}

/// Open another program's SQLite database (agent-deck's) strictly
/// read-only, creating no files next to it: a cleanly closed WAL-mode
/// database (see [`closed_wal`]) is opened `immutable` (a writer arriving
/// meanwhile writes to its own new `-wal`, not to the file read here). A
/// rollback-journal database creates no files for readers and is opened
/// normally, with locking.
pub fn open_read_only_conn(path: &Path, busy: Duration) -> rusqlite::Result<Connection> {
    read_only_conn(path, busy, closed_wal(path))
}

/// Remove the `-wal`/`-shm` files a read-only connection left next to a
/// WAL-mode database, the way SQLite's last connection does: open it
/// read-write (never created), read the header, close. When another
/// connection has it open by then, nothing is removed (the files are in
/// use); a WAL holding another process's committed frames is checkpointed
/// first, as by any agent-swarm command. Best effort.
fn tidy_side_files(path: &Path) {
    let Ok(conn) = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return;
    };
    let _ = conn.busy_timeout(Duration::from_millis(200));
    let _ = conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0));
    let _ = conn.close();
}

/// Make the database and its WAL files private (0600): they hold pane
/// output and inbox bodies. Best effort.
fn restrict_files(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    for suffix in ["", "-wal", "-shm"] {
        let p = sibling(path, suffix);
        if let Ok(m) = std::fs::metadata(&p) {
            if m.permissions().mode() & 0o077 != 0 {
                let _ = std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600));
            }
        }
    }
}

/// True when `e` is a UNIQUE constraint failure naming `what`: a column
/// (`sessions.tmux_session`) or an expression index (`sessions_group_title`).
pub fn is_unique_violation(e: &Error, what: &str) -> bool {
    matches!(
        e,
        Error::Db(rusqlite::Error::SqliteFailure(f, Some(msg)))
            if f.code == rusqlite::ErrorCode::ConstraintViolation && msg.contains(what)
    )
}

/// The index that keeps titles unique within a group (schema v5).
const TITLE_INDEX: &str = "sessions_group_title";

/// "where" a title is taken: `in group 'g'` or `among the ungrouped
/// sessions`.
fn group_phrase(group: Option<&str>) -> String {
    match group {
        Some(g) => format!("in group '{g}'"),
        None => "among the ungrouped sessions".to_string(),
    }
}

/// The user-facing error for a title already used in `group` (`None`:
/// the ungrouped sessions, which count as one group).
pub fn title_taken_error(title: &str, group: Option<&str>) -> Error {
    Error::Invalid(format!(
        "a session titled '{title}' already exists {}",
        group_phrase(group)
    ))
}

/// Turn a unique-title violation into the user-facing "already exists" error.
fn title_conflict(e: Error, title: &str, group: Option<&str>) -> Error {
    if is_unique_violation(&e, TITLE_INDEX) {
        title_taken_error(title, group)
    } else {
        e
    }
}

impl Db {
    /// Open (creating if needed) and migrate the database at `path`.
    pub fn open(path: &Path) -> Result<Db> {
        let t = Instant::now();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|e| Error::io(format!("creating {}", dir.display()), e))?;
        }
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_URI,
        )
        .map_err(|e| Error::from(e).at_db(path))?;
        let db = Db::init(conn, path.to_path_buf()).map_err(|e| e.at_db(path))?;
        restrict_files(path);
        perf::record("db.open", t.elapsed());
        Ok(db)
    }

    /// Open an existing database for a Claude hook: never created, never
    /// migrated, and every wait for a lock bounded by `busy` (a hook must
    /// not stall Claude). `Ok(None)` when the database does not exist or has
    /// another schema version (the next agent-swarm command migrates it).
    pub fn open_for_hook(path: &Path, busy: Duration) -> Result<Option<Db>> {
        if !path.is_file() {
            return Ok(None);
        }
        let t = Instant::now();
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(busy)?;
        let v: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if v != SCHEMA_VERSION {
            return Ok(None);
        }
        conn.execute_batch("PRAGMA foreign_keys=ON; PRAGMA temp_store=MEMORY;")?;
        perf::record("db.open", t.elapsed());
        Ok(Some(Db {
            conn,
            path: path.to_path_buf(),
            cols: SESSION_COLS.to_string(),
            schema: v,
            tidy_on_drop: false,
        }))
    }

    /// Open an existing database without the ability to write: no file is
    /// created, no migration runs and every write fails (`query_only`). An
    /// older schema is accepted (reads of v1 columns work); a newer one is
    /// rejected. Used by `doctor` and `import --dry-run`.
    pub fn open_read_only(path: &Path) -> Result<Db> {
        Db::open_read_only_inner(path).map_err(|e| e.at_db(path))
    }

    fn open_read_only_inner(path: &Path) -> Result<Db> {
        let t = Instant::now();
        // (doctor and dry runs must create no files next to the store: see
        // `tidy_on_drop`; it is our own store, so the read takes locks as
        // usual instead of reading it `immutable` under busy writers)
        let tidy_on_drop = closed_wal(path);
        let conn = read_only_conn(path, BUSY_TIMEOUT, false)?;
        let mut db = Db {
            conn,
            path: path.to_path_buf(),
            cols: SESSION_COLS.to_string(),
            schema: SCHEMA_VERSION,
            tidy_on_drop,
        };
        let v = db.schema_version()?;
        if v == 0 && !db.has_table("sessions")? {
            // An empty store (a 0-byte file, or one whose creation is
            // under way): nothing to read; the next writing command
            // initialises it. An empty in-memory store stands in.
            let mut empty = Db::open_in_memory()?;
            empty.path = path.to_path_buf();
            return Ok(empty);
        }
        if v > SCHEMA_VERSION {
            return Err(Error::SchemaTooNew {
                path: db.path.clone(),
                found: v,
                supported: SCHEMA_VERSION,
            });
        }
        db.schema = v;
        if v < 3 {
            db.cols = format!(
                "{SESSION_COLS_V1}, {SESSION_COLS_V3_COMPAT}, {SESSION_COLS_V4_COMPAT}, \
                 {SESSION_COLS_V6_COMPAT}"
            );
        } else if v < 4 {
            db.cols = format!(
                "{SESSION_COLS_V1}, {SESSION_COLS_V3}, {SESSION_COLS_V4_COMPAT}, \
                 {SESSION_COLS_V6_COMPAT}"
            );
        } else if v < 6 {
            db.cols = format!(
                "{SESSION_COLS_V1}, {SESSION_COLS_V3}, {SESSION_COLS_V4}, {SESSION_COLS_V6_COMPAT}"
            );
        }
        perf::record("db.open", t.elapsed());
        Ok(db)
    }

    /// Schema version this connection reads (after migration for writable
    /// opens; as found for read-only ones).
    pub fn schema(&self) -> i64 {
        self.schema
    }

    /// Whether the death-record table exists (schema v3+).
    pub fn has_deaths(&self) -> bool {
        self.schema >= 3
    }

    /// Whether a table named `table` exists.
    pub fn has_table(&self, table: &str) -> Result<bool> {
        let mut stmt = self
            .conn
            .prepare("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1")?;
        Ok(stmt.exists([table])?)
    }

    /// Whether `table` has a column named `column` (used to read databases
    /// that are older than this binary without migrating them).
    pub fn has_column(&self, table: &str, column: &str) -> Result<bool> {
        let mut stmt = self
            .conn
            .prepare("SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2")?;
        Ok(stmt.exists(params![table, column])?)
    }

    /// A private in-memory database (tests).
    pub fn open_in_memory() -> Result<Db> {
        let conn = Connection::open_in_memory()?;
        Db::init(conn, PathBuf::from(":memory:"))
    }

    fn init(conn: Connection, path: PathBuf) -> Result<Db> {
        conn.busy_timeout(BUSY_TIMEOUT)?;
        // A database of a newer agent-swarm is refused before anything is
        // written to it (switching it to WAL rewrites its header).
        let v: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if v > SCHEMA_VERSION {
            return Err(Error::SchemaTooNew {
                path,
                found: v,
                supported: SCHEMA_VERSION,
            });
        }
        set_wal(&conn)?;
        conn.execute_batch(
            "PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON; PRAGMA temp_store=MEMORY;",
        )?;
        let db = Db {
            conn,
            path,
            cols: SESSION_COLS.to_string(),
            schema: SCHEMA_VERSION,
            tidy_on_drop: false,
        };
        db.migrate()?;
        Ok(db)
    }

    fn migrate(&self) -> Result<()> {
        let v = self.schema_version()?;
        if v == SCHEMA_VERSION {
            return Ok(());
        }
        if v > SCHEMA_VERSION {
            return Err(Error::SchemaTooNew {
                path: self.path.clone(),
                found: v,
                supported: SCHEMA_VERSION,
            });
        }
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        // Re-read under the write lock: another process may have migrated.
        let v: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if v > SCHEMA_VERSION {
            return Err(Error::SchemaTooNew {
                path: self.path.clone(),
                found: v,
                supported: SCHEMA_VERSION,
            });
        }
        if v == SCHEMA_VERSION {
            // (not "migrated from v4 to v4")
            return Ok(());
        }
        let start = usize::try_from(v).unwrap_or(0);
        for (i, sql) in MIGRATIONS.iter().enumerate().skip(start) {
            tx.execute_batch(sql)?;
            tx.pragma_update(None, "user_version", (i + 1) as i64)?;
        }
        tx.commit()?;
        log::info!("database migrated from v{v} to v{SCHEMA_VERSION}");
        Ok(())
    }

    pub fn schema_version(&self) -> Result<i64> {
        Ok(self
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))?)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Raw connection access for advanced queries (read-only use preferred).
    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    /// Run `f` inside a short `BEGIN IMMEDIATE` transaction.
    pub fn write<T>(&self, f: impl FnOnce(&Transaction<'_>) -> Result<T>) -> Result<T> {
        let t = Instant::now();
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let out = f(&tx)?;
        tx.commit()?;
        perf::record("db.write", t.elapsed());
        Ok(out)
    }

    // ----- sessions -------------------------------------------------------

    /// Insert a session row. A title taken in its group is an
    /// [`Error::Invalid`] ("already exists"); uniqueness is enforced by the
    /// database, so this is atomic.
    pub fn insert_session(&self, s: &Session) -> Result<()> {
        self.write(|tx| insert_session_tx(tx, s))
            .map_err(|e| title_conflict(e, &s.title, s.group.as_deref()))
    }

    /// Insert a session, choosing its title atomically: the check and the
    /// insert run in one `BEGIN IMMEDIATE` transaction. When the title is
    /// taken in the session's group, `dedupe` picks `<title>-2`, `<title>-3`,
    /// ...; otherwise it is an "already exists" error. Returns the session
    /// as stored.
    pub fn insert_session_titled(&self, mut s: Session, dedupe: bool) -> Result<Session> {
        let requested = s.title.clone();
        let group = s.group.clone();
        self.write(|tx| {
            let mut n = 2;
            while title_holder_tx(tx, s.group.as_deref(), &s.title)?.is_some() {
                if !dedupe {
                    return Err(title_taken_error(&s.title, s.group.as_deref()));
                }
                s.title = with_suffix(&requested, &format!("-{n}"), MAX_TITLE_CHARS);
                n += 1;
            }
            insert_session_tx(tx, &s)
        })
        .map_err(|e| title_conflict(e, &requested, group.as_deref()))?;
        Ok(s)
    }

    /// The `imported_from` provenance of a session (e.g. `agent-deck:<id>`).
    /// Returns None on databases older than schema v2.
    pub fn imported_from(&self, id: &str) -> Result<Option<String>> {
        if !self.has_column("sessions", "imported_from")? {
            return Ok(None);
        }
        Ok(self
            .conn
            .query_row(
                "SELECT imported_from FROM sessions WHERE id = ?1",
                [id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten())
    }

    pub fn get_session(&self, id: &str) -> Result<Option<Session>> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {} FROM sessions WHERE id = ?1", self.cols),
                [id],
                row_to_session,
            )
            .optional()?)
    }

    /// All sessions ordered by group, creation time.
    pub fn list_sessions(&self, include_archived: bool) -> Result<Vec<Session>> {
        let t = Instant::now();
        let cols = &self.cols;
        let sql = if include_archived {
            format!(
                "SELECT {cols} FROM sessions ORDER BY group_name IS NOT NULL, group_name, created_at, id"
            )
        } else {
            format!(
                "SELECT {cols} FROM sessions WHERE archived_at IS NULL \
                 ORDER BY group_name IS NOT NULL, group_name, created_at, id"
            )
        };
        let mut stmt = self.conn.prepare_cached(&sql)?;
        let rows = stmt
            .query_map([], row_to_session)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        perf::record("db.list_sessions", t.elapsed());
        Ok(rows)
    }

    pub fn children_of(&self, parent_id: &str) -> Result<Vec<Session>> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {} FROM sessions WHERE parent_id = ?1 ORDER BY created_at, id",
            self.cols
        ))?;
        let rows = stmt
            .query_map([parent_id], row_to_session)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Delete a session row (inbox rows cascade, children are unlinked).
    pub fn delete_session(&self, id: &str, now: i64) -> Result<bool> {
        self.write(|tx| {
            let n = tx.execute("DELETE FROM sessions WHERE id = ?1", [id])?;
            if n > 0 {
                insert_event_tx(tx, Some(id), "removed", None, now)?;
            }
            Ok(n > 0)
        })
    }

    /// Rename; a title another session of the same group uses is an
    /// "already exists" error (checked inside the write transaction and
    /// backed by the unique index, so it cannot race).
    pub fn rename_session(&self, id: &str, title: &str) -> Result<bool> {
        self.write(|tx| {
            let Some((_, group)) = title_and_group_tx(tx, id)? else {
                return Ok(false);
            };
            if title_holder_tx(tx, group.as_deref(), title)?.is_some_and(|h| h != id) {
                return Err(title_taken_error(title, group.as_deref()));
            }
            Ok(tx.execute(
                "UPDATE sessions SET title = ?2 WHERE id = ?1",
                params![id, title],
            )? > 0)
        })
    }

    /// Move a session into `group` (created if missing) or out of any group.
    /// Refused when the target group (or the ungrouped sessions) already
    /// has a session with this title: nothing is changed then.
    pub fn set_session_group(&self, id: &str, group: Option<&str>, now: i64) -> Result<bool> {
        self.write(|tx| {
            let Some((title, _)) = title_and_group_tx(tx, id)? else {
                return Ok(false);
            };
            if title_holder_tx(tx, group, &title)?.is_some_and(|h| h != id) {
                return Err(Error::Invalid(format!(
                    "cannot move '{title}': a session titled '{title}' already exists {}; \
                     rename one of them first",
                    group_phrase(group)
                )));
            }
            if let Some(g) = group {
                ensure_group_tx(tx, g, now)?;
            }
            Ok(tx.execute(
                "UPDATE sessions SET group_name = ?2 WHERE id = ?1",
                params![id, group],
            )? > 0)
        })
    }

    /// Archive (`Some(time)`) or unarchive. Archiving also clears
    /// `desired_running`: an archived session is never recovered.
    pub fn set_archived(&self, id: &str, archived_at: Option<i64>) -> Result<bool> {
        self.write(|tx| {
            Ok(tx.execute(
                "UPDATE sessions SET archived_at = ?2, \
                 desired_running = CASE WHEN ?2 IS NULL THEN desired_running ELSE 0 END \
                 WHERE id = ?1",
                params![id, archived_at],
            )? > 0)
        })
    }

    /// Set or clear `desired_running`.
    pub fn set_desired_running(&self, id: &str, desired: bool) -> Result<bool> {
        self.write(|tx| {
            Ok(tx.execute(
                "UPDATE sessions SET desired_running = ?2 WHERE id = ?1",
                params![id, desired],
            )? > 0)
        })
    }

    /// An explicit stop: `stopped` (source user), not meant to run any more,
    /// and the current launch closed without a death record.
    pub fn mark_stopped_by_user(&self, id: &str, detail: &str, now: i64) -> Result<bool> {
        self.write(|tx| {
            tx.execute(
                "UPDATE sessions SET desired_running = 0, ended_gen = launch_gen WHERE id = ?1",
                [id],
            )?;
            set_status_tx(
                tx,
                id,
                Status::Stopped,
                StatusSource::User,
                Some(detail),
                now,
            )
        })
    }

    /// Facts about the launch `launch_gen` learned after tmux created it
    /// (no-op if the session was relaunched meanwhile).
    pub fn set_launch_info(
        &self,
        id: &str,
        launch_gen: i64,
        info: &LaunchInfo<'_>,
    ) -> Result<bool> {
        self.write(|tx| {
            Ok(tx.execute(
                "UPDATE sessions SET launch_server_start = COALESCE(?3, launch_server_start), \
                 launch_server_unit = COALESCE(?4, launch_server_unit), \
                 launch_unit = COALESCE(?5, launch_unit), \
                 launch_pane_id = COALESCE(?6, launch_pane_id), \
                 launch_pane_pid = COALESCE(?7, launch_pane_pid), \
                 launch_pane_start = COALESCE(?8, launch_pane_start) \
                 WHERE id = ?1 AND launch_gen = ?2",
                params![
                    id,
                    launch_gen,
                    info.server_start,
                    info.server_unit,
                    info.unit,
                    info.pane_id.filter(|p| !p.is_empty()),
                    info.pane_pid,
                    info.pane_start
                ],
            )? > 0)
        })
    }

    /// Close the current launch without a death record (a restart): status
    /// `stopped` (source user), `ended_gen = launch_gen`; `desired_running`
    /// is kept. Written *before* the tmux session is killed, so a concurrent
    /// status pass never mistakes the kill for a death.
    pub fn close_launch(&self, id: &str, detail: &str, now: i64) -> Result<bool> {
        self.write(|tx| {
            tx.execute(
                "UPDATE sessions SET ended_gen = launch_gen WHERE id = ?1",
                [id],
            )?;
            set_status_tx(
                tx,
                id,
                Status::Stopped,
                StatusSource::User,
                Some(detail),
                now,
            )
        })
    }

    /// Record a launch's end outside a status pass (a failed launch, or a
    /// dead pane found by `session start`): set the status, close the launch,
    /// keep or clear `desired_running` and store the death, in one write.
    /// With `expected_rev`, nothing happens if the row changed meanwhile.
    pub fn record_death(&self, d: &NewDeath<'_>, expected_rev: Option<i64>) -> Result<bool> {
        self.write(|tx| record_death_tx(tx, d, expected_rev))
    }

    /// Death records of one session, newest first (with tails).
    pub fn deaths_for(&self, session_id: &str, limit: usize) -> Result<Vec<DeathRecord>> {
        if !self.has_deaths() {
            return Ok(Vec::new());
        }
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {DEATH_COLS} FROM session_deaths WHERE session_id = ?1 ORDER BY id DESC LIMIT ?2"
        ))?;
        let rows = stmt
            .query_map(params![session_id, limit], row_to_death)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// The newest death record of every session (without tails).
    pub fn last_deaths(&self) -> Result<HashMap<String, DeathRecord>> {
        if !self.has_deaths() {
            return Ok(HashMap::new());
        }
        let t = Instant::now();
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {DEATH_COLS_NO_TAIL} FROM session_deaths \
             WHERE id IN (SELECT MAX(id) FROM session_deaths GROUP BY session_id)"
        ))?;
        let rows = stmt
            .query_map([], row_to_death)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        perf::record("db.last_deaths", t.elapsed());
        Ok(rows
            .into_iter()
            .map(|d| (d.session_id.clone(), d))
            .collect())
    }

    /// The newest `per_session` death records (without tails) of each of
    /// `ids`, newest first.
    pub fn recent_deaths(
        &self,
        ids: &[&str],
        per_session: usize,
    ) -> Result<HashMap<String, Vec<DeathRecord>>> {
        let mut out: HashMap<String, Vec<DeathRecord>> = HashMap::new();
        if !self.has_deaths() || ids.is_empty() {
            return Ok(out);
        }
        let limit = i64::try_from(per_session).unwrap_or(i64::MAX);
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {DEATH_COLS_NO_TAIL} FROM session_deaths WHERE session_id = ?1 \
             ORDER BY id DESC LIMIT ?2"
        ))?;
        for id in ids {
            let rows = stmt
                .query_map(params![id, limit], row_to_death)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            out.insert((*id).to_string(), rows);
        }
        Ok(out)
    }

    /// Deaths detected since `since_ms`, grouped by cause: (cause, count,
    /// how many were fast), most frequent first.
    pub fn death_counts_since(&self, since_ms: i64) -> Result<Vec<(Cause, i64, i64)>> {
        if !self.has_deaths() {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare_cached(
            "SELECT cause, COUNT(*), SUM(fast) FROM session_deaths \
             WHERE COALESCE(died_at, detected_at) >= ?1 GROUP BY cause ORDER BY COUNT(*) DESC, cause",
        )?;
        let rows = stmt
            .query_map([since_ms], |r| {
                let c: String = r.get(0)?;
                Ok((
                    c,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows
            .into_iter()
            .filter_map(|(c, n, f)| Cause::parse(&c).map(|c| (c, n, f)))
            .collect())
    }

    /// Unconditionally set the status (bumps `status_rev`) and log an event.
    pub fn set_status(
        &self,
        id: &str,
        status: Status,
        source: StatusSource,
        detail: Option<&str>,
        now: i64,
    ) -> Result<bool> {
        self.write(|tx| set_status_tx(tx, id, status, source, detail, now))
    }

    /// Set the status only if the row still has `expected_rev` (CAS).
    pub fn set_status_if_rev(
        &self,
        id: &str,
        expected_rev: i64,
        status: Status,
        source: StatusSource,
        detail: Option<&str>,
        now: i64,
    ) -> Result<bool> {
        self.write(|tx| {
            let n = tx.execute(
                "UPDATE sessions SET status = ?3, status_source = ?4, status_detail = ?5, \
                 status_updated_at = ?6, status_rev = status_rev + 1 \
                 WHERE id = ?1 AND status_rev = ?2",
                params![
                    id,
                    expected_rev,
                    status.as_str(),
                    source.as_str(),
                    detail,
                    now
                ],
            )?;
            if n > 0 {
                insert_event_tx(tx, Some(id), &format!("status:{status}"), detail, now)?;
            }
            Ok(n > 0)
        })
    }

    /// Record the claude conversation id and whether it can be resumed.
    pub fn set_tool_session(
        &self,
        id: &str,
        tool_session_id: Option<&str>,
        resumable: bool,
    ) -> Result<()> {
        self.write(|tx| {
            tx.execute(
                "UPDATE sessions SET tool_session_id = ?2, tool_resumable = ?3 WHERE id = ?1",
                params![id, tool_session_id, resumable],
            )?;
            Ok(())
        })
    }

    /// Mark a session as starting, record its conversation id and the new
    /// launch generation, in one write. The session is now meant to be
    /// running; the launch facts of the previous launch are reset.
    ///
    /// A compare-and-set: it only applies while the stored generation is
    /// still `launch_gen - 1` and that launch has ended (or never began).
    /// Returns false (and writes nothing) when another start won the race,
    /// or the current launch is still open.
    pub fn mark_starting(
        &self,
        id: &str,
        tool_session_id: Option<&str>,
        resumable: bool,
        launch_gen: i64,
        detail: Option<&str>,
        now: i64,
    ) -> Result<bool> {
        let boot = crate::core::util::boot_id();
        self.write(|tx| {
            let n = tx.execute(
                "UPDATE sessions SET tool_session_id = ?2, tool_resumable = ?3, last_activity_at = ?4, \
                 launch_gen = ?5, desired_running = 1, started_at = ?4, launch_boot_id = ?6, \
                 launch_server_start = NULL, launch_unit = NULL, launch_server_unit = NULL, \
                 launch_pane_id = NULL, launch_pane_pid = NULL, launch_pane_start = NULL \
                 WHERE id = ?1 AND launch_gen = ?5 - 1 AND ended_gen >= launch_gen",
                params![id, tool_session_id, resumable, now, launch_gen, boot],
            )?;
            if n == 0 {
                return Ok(false);
            }
            set_status_tx(tx, id, Status::Starting, StatusSource::User, detail, now)?;
            Ok(true)
        })
    }

    // ----- groups ---------------------------------------------------------

    pub fn ensure_group(&self, name: &str, now: i64) -> Result<()> {
        self.write(|tx| ensure_group_tx(tx, name, now))
    }

    pub fn group_exists(&self, name: &str) -> Result<bool> {
        Ok(self
            .conn
            .query_row("SELECT 1 FROM groups WHERE name = ?1", [name], |_| Ok(()))
            .optional()?
            .is_some())
    }

    /// Groups with their session counts (sessions referencing a group name
    /// always have a row thanks to the foreign key).
    pub fn list_groups(&self) -> Result<Vec<Group>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT g.name, g.sort_order, g.collapsed, g.created_at, \
             (SELECT COUNT(*) FROM sessions s WHERE s.group_name = g.name AND s.archived_at IS NULL) \
             FROM groups g ORDER BY g.sort_order, g.name",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(Group {
                    name: r.get(0)?,
                    sort_order: r.get(1)?,
                    collapsed: r.get(2)?,
                    created_at: r.get(3)?,
                    session_count: r.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Delete a group; its sessions become ungrouped. Returns false if the
    /// group did not exist. Refused (nothing changes) when one of its
    /// sessions has a title an ungrouped session already uses: the
    /// ungrouped sessions count as one group, where titles are unique too.
    pub fn delete_group(&self, name: &str) -> Result<bool> {
        self.write(|tx| {
            let clashes: Vec<String> = tx
                .prepare(
                    "SELECT s.title FROM sessions s JOIN sessions u \
                     ON u.group_name IS NULL AND u.title = s.title \
                     WHERE s.group_name = ?1 ORDER BY s.title",
                )?
                .query_map([name], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<_>>()?;
            if !clashes.is_empty() {
                let list: Vec<String> = clashes.iter().map(|t| format!("'{t}'")).collect();
                return Err(Error::Invalid(format!(
                    "cannot delete group '{name}': its sessions would become ungrouped, but \
                     ungrouped sessions already use the title(s) {}; rename or move those \
                     sessions first",
                    list.join(", ")
                )));
            }
            Ok(tx.execute("DELETE FROM groups WHERE name = ?1", [name])? > 0)
        })
    }

    /// Rename a group; its sessions (archived ones too) follow through the
    /// foreign key's `ON UPDATE CASCADE`, its order and collapsed flag stay.
    /// `from = None` names the ungrouped sessions (archived ones too): they
    /// all move into the new group `to` (added last). Returns false if
    /// `from` did not exist (or there is no ungrouped session). Refused
    /// when a group named `to` already exists (move the sessions with
    /// `group move` instead).
    pub fn rename_group(&self, from: Option<&str>, to: &str, now: i64) -> Result<bool> {
        self.write(|tx| {
            let exists = |name: &str| -> Result<bool> {
                Ok(tx
                    .query_row("SELECT 1 FROM groups WHERE name = ?1", [name], |_| Ok(()))
                    .optional()?
                    .is_some())
            };
            let found = match from {
                Some(f) => exists(f)?,
                None => tx
                    .query_row(
                        "SELECT 1 FROM sessions WHERE group_name IS NULL LIMIT 1",
                        [],
                        |_| Ok(()),
                    )
                    .optional()?
                    .is_some(),
            };
            if !found {
                return Ok(false);
            }
            if from == Some(to) {
                return Ok(true);
            }
            if exists(to)? {
                let what = match from {
                    Some(f) => format!("rename group '{f}' to '{to}'"),
                    None => format!("move the ungrouped sessions to a new group '{to}'"),
                };
                return Err(Error::Invalid(format!(
                    "cannot {what}: a group named '{to}' already exists; move the sessions \
                     with `group move` instead"
                )));
            }
            match from {
                Some(f) => {
                    tx.execute(
                        "UPDATE groups SET name = ?2 WHERE name = ?1",
                        params![f, to],
                    )?;
                }
                None => {
                    ensure_group_tx(tx, to, now)?;
                    tx.execute(
                        "UPDATE sessions SET group_name = ?1 WHERE group_name IS NULL",
                        [to],
                    )?;
                }
            }
            Ok(true)
        })
    }

    pub fn set_group_collapsed(&self, name: &str, collapsed: bool) -> Result<bool> {
        self.write(|tx| {
            Ok(tx.execute(
                "UPDATE groups SET collapsed = ?2 WHERE name = ?1",
                params![name, collapsed],
            )? > 0)
        })
    }

    // ----- inbox ----------------------------------------------------------

    pub fn push_inbox(
        &self,
        to: &str,
        from: Option<&str>,
        kind: &str,
        body: &str,
        now: i64,
    ) -> Result<()> {
        self.write(|tx| insert_inbox_tx(tx, to, from, kind, body, now))
    }

    /// Return and delete all inbox items for `session_id` (atomic).
    pub fn drain_inbox(&self, session_id: &str) -> Result<Vec<InboxItem>> {
        self.write(|tx| {
            let items = select_inbox(tx, session_id)?;
            if let Some(last) = items.last() {
                tx.execute(
                    "DELETE FROM inbox WHERE session_id = ?1 AND id <= ?2",
                    params![session_id, last.id],
                )?;
            }
            Ok(items)
        })
    }

    /// Return inbox items without deleting them.
    pub fn peek_inbox(&self, session_id: &str) -> Result<Vec<InboxItem>> {
        select_inbox(&self.conn, session_id)
    }

    /// Inbox items from another session that have not been typed into the
    /// recipient's pane yet (oldest first).
    pub fn pending_wakes(&self) -> Result<Vec<PendingWake>> {
        self.pending_wakes_since(i64::MIN)
    }

    /// [`Db::pending_wakes`] posted at or after `since` (ms).
    pub fn pending_wakes_since(&self, since: i64) -> Result<Vec<PendingWake>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, session_id, from_session_id, kind, body, notice, created_at FROM inbox \
             WHERE woke_at IS NULL AND from_session_id IS NOT NULL AND created_at >= ?1 ORDER BY id",
        )?;
        let rows = stmt
            .query_map([since], |r| {
                Ok(PendingWake {
                    id: r.get(0)?,
                    session_id: r.get(1)?,
                    from_session_id: r.get(2)?,
                    kind: r.get(3)?,
                    body: r.get(4)?,
                    notice: r.get(5)?,
                    created_at: r.get(6)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Claim inbox items for waking (compare-and-set on `woke_at IS NULL`).
    /// Returns the ids this caller won; concurrent callers never win the
    /// same item, which makes each wake happen at most once.
    pub fn claim_wakes(&self, ids: &[i64], now: i64) -> Result<Vec<i64>> {
        self.write(|tx| {
            let mut won = Vec::with_capacity(ids.len());
            for id in ids {
                let n = tx
                    .prepare_cached(
                        "UPDATE inbox SET woke_at = ?2 WHERE id = ?1 AND woke_at IS NULL",
                    )?
                    .execute(params![id, now])?;
                if n > 0 {
                    won.push(*id);
                }
            }
            Ok(won)
        })
    }

    /// Release claims after a failed wake so a later pass retries.
    pub fn unclaim_wakes(&self, ids: &[i64]) -> Result<()> {
        self.write(|tx| {
            for id in ids {
                tx.prepare_cached("UPDATE inbox SET woke_at = NULL WHERE id = ?1")?
                    .execute([id])?;
            }
            Ok(())
        })
    }

    // ----- events ---------------------------------------------------------

    pub fn add_event(
        &self,
        session_id: Option<&str>,
        kind: &str,
        detail: Option<&str>,
        now: i64,
    ) -> Result<()> {
        self.write(|tx| insert_event_tx(tx, session_id, kind, detail, now))
    }

    /// Most recent events (newest last), optionally for one session.
    pub fn list_events(&self, session_id: Option<&str>, limit: usize) -> Result<Vec<EventRow>> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, session_id, kind, detail, created_at FROM events \
             WHERE ?1 IS NULL OR session_id = ?1 ORDER BY id DESC LIMIT ?2",
        )?;
        let mut rows = stmt
            .query_map(params![session_id, limit], |r| {
                Ok(EventRow {
                    id: r.get(0)?,
                    session_id: r.get(1)?,
                    kind: r.get(2)?,
                    detail: r.get(3)?,
                    created_at: r.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.reverse();
        Ok(rows)
    }

    pub fn count_events(&self, session_id: &str, kind: &str) -> Result<i64> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM events WHERE session_id = ?1 AND kind = ?2",
            params![session_id, kind],
            |r| r.get(0),
        )?)
    }

    /// Keep only the newest `keep` events. Returns rows deleted.
    pub fn prune_events(&self, keep: i64) -> Result<usize> {
        self.write(|tx| {
            Ok(tx.execute(
                "DELETE FROM events WHERE id <= (SELECT COALESCE(MAX(id), 0) FROM events) - ?1",
                [keep],
            )?)
        })
    }

    pub fn event_count(&self) -> Result<i64> {
        Ok(self
            .conn
            .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))?)
    }

    // ----- meta -----------------------------------------------------------

    pub fn get_meta(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
            .optional()?)
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.write(|tx| {
            tx.execute(
                "INSERT INTO meta(key, value) VALUES (?1, ?2) \
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![key, value],
            )?;
            Ok(())
        })
    }

    /// Store the value of `from` under `to` instead (replacing what `to`
    /// held). With no value at `from`, `to` is removed too: afterwards `to`
    /// holds what `from` held, and nothing else. Returns whether `from` had
    /// a value.
    pub fn move_meta(&self, from: &str, to: &str) -> Result<bool> {
        if from == to {
            return Ok(self.get_meta(from)?.is_some());
        }
        self.write(|tx| {
            let value: Option<String> = tx
                .query_row("SELECT value FROM meta WHERE key = ?1", [from], |r| {
                    r.get(0)
                })
                .optional()?;
            tx.execute("DELETE FROM meta WHERE key = ?1", [to])?;
            if let Some(v) = &value {
                tx.execute(
                    "INSERT INTO meta(key, value) VALUES (?1, ?2)",
                    params![to, v],
                )?;
                tx.execute("DELETE FROM meta WHERE key = ?1", [from])?;
            }
            Ok(value.is_some())
        })
    }

    /// The value of `key`, storing `value` first when there is none (the
    /// first writer wins). Returns the stored value.
    pub fn meta_or_insert(&self, key: &str, value: &str) -> Result<String> {
        self.write(|tx| {
            tx.execute(
                "INSERT INTO meta(key, value) VALUES (?1, ?2) ON CONFLICT(key) DO NOTHING",
                params![key, value],
            )?;
            Ok(tx.query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))?)
        })
    }

    // ----- metrics --------------------------------------------------------

    pub fn list_metrics(&self) -> Result<Vec<MetricRow>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT name, count, total_us, max_us, last_us, ewma_us, updated_at FROM metrics ORDER BY name",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(MetricRow {
                    name: r.get(0)?,
                    count: r.get(1)?,
                    total_us: r.get(2)?,
                    max_us: r.get(3)?,
                    last_us: r.get(4)?,
                    ewma_us: r.get(5)?,
                    updated_at: r.get(6)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn reset_metrics(&self) -> Result<()> {
        self.write(|tx| {
            tx.execute("DELETE FROM metrics", [])?;
            Ok(())
        })
    }

    // ----- maintenance ----------------------------------------------------

    /// `PRAGMA quick_check`; returns "ok" when healthy.
    pub fn quick_check(&self) -> Result<String> {
        let mut stmt = self.conn.prepare("PRAGMA quick_check")?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows.join("; "))
    }

    /// All session ids (cheap; used by gc).
    pub fn session_ids(&self) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare_cached("SELECT id FROM sessions")?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }
}

// ----- transaction helpers (usable inside Db::write closures) -------------

/// Facts about a launch learned once tmux created it
/// ([`Db::set_launch_info`]). `None` fields are left as they are.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LaunchInfo<'a> {
    /// The server's `start_time`, unix seconds.
    pub server_start: Option<i64>,
    pub server_unit: Option<&'a str>,
    /// The pane's systemd unit.
    pub unit: Option<&'a str>,
    /// The launch's pane (`%N`).
    pub pane_id: Option<&'a str>,
    pub pane_pid: Option<i64>,
    /// The pane process's start time (clock ticks since boot).
    pub pane_start: Option<i64>,
}

/// A launch's end to record (see [`record_death_tx`]).
#[derive(Debug, Clone)]
pub struct NewDeath<'a> {
    pub session_id: &'a str,
    pub launch_gen: i64,
    pub verdict: &'a Verdict,
    pub started_at: Option<i64>,
    pub detected_at: i64,
    pub tail: Option<&'a str>,
    pub unit: Option<&'a str>,
    pub server_unit: Option<&'a str>,
    /// Write the verdict's status into the row (source `tmux`).
    pub set_status: bool,
}

/// Record a launch's end in one transaction: optionally set the status,
/// close the launch (`ended_gen = launch_gen`), clear `desired_running` for
/// a clean exit, insert the death record and prune old ones. With
/// `expected_rev`, it is a compare-and-set: returns false and does nothing
/// when the row changed since it was read, or when the launch generation is
/// no longer the one that ended.
pub(crate) fn record_death_tx(
    tx: &Transaction<'_>,
    d: &NewDeath<'_>,
    expected_rev: Option<i64>,
) -> Result<bool> {
    let v = d.verdict;
    let keep = v.keeps_desired_running();
    let n = if d.set_status {
        tx.prepare_cached(
            "UPDATE sessions SET status = ?3, status_source = 'tmux', status_detail = ?4, \
             status_updated_at = ?5, status_rev = status_rev + 1, ended_gen = launch_gen, \
             desired_running = CASE WHEN ?6 THEN desired_running ELSE 0 END \
             WHERE id = ?1 AND launch_gen = ?2 AND (?7 IS NULL OR status_rev = ?7)",
        )?
        .execute(params![
            d.session_id,
            d.launch_gen,
            v.status.as_str(),
            v.detail,
            d.detected_at,
            keep,
            expected_rev
        ])?
    } else {
        tx.prepare_cached(
            "UPDATE sessions SET ended_gen = launch_gen, \
             desired_running = CASE WHEN ?3 THEN desired_running ELSE 0 END \
             WHERE id = ?1 AND launch_gen = ?2 AND (?4 IS NULL OR status_rev = ?4)",
        )?
        .execute(params![d.session_id, d.launch_gen, keep, expected_rev])?
    };
    if n == 0 {
        return Ok(false);
    }
    if d.set_status {
        insert_event_tx(
            tx,
            Some(d.session_id),
            &format!("status:{}", v.status),
            Some(&v.detail),
            d.detected_at,
        )?;
    }
    tx.prepare_cached(
        "INSERT INTO session_deaths (session_id, launch_gen, cause, exit_status, exit_signal, \
         started_at, died_at, detected_at, uptime_ms, fast, summary, tail, unit, server_unit) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
    )?
    .execute(params![
        d.session_id,
        d.launch_gen,
        v.cause.as_str(),
        v.exit_status,
        v.exit_signal,
        d.started_at,
        v.died_at,
        d.detected_at,
        v.uptime_ms,
        v.fast,
        v.summary,
        d.tail,
        d.unit.filter(|u| !u.is_empty()),
        d.server_unit.filter(|u| !u.is_empty()),
    ])?;
    tx.prepare_cached(
        "DELETE FROM session_deaths WHERE session_id = ?1 AND id NOT IN \
         (SELECT id FROM session_deaths WHERE session_id = ?1 ORDER BY id DESC LIMIT ?2)",
    )?
    .execute(params![d.session_id, crate::core::death::KEEP_PER_SESSION])?;
    insert_event_tx(
        tx,
        Some(d.session_id),
        "death",
        Some(&v.summary),
        d.detected_at,
    )?;
    Ok(true)
}

/// Fill in the pane unit of launch `launch_gen` if it is not known yet.
pub(crate) fn set_launch_unit_tx(
    tx: &Transaction<'_>,
    id: &str,
    launch_gen: i64,
    unit: &str,
) -> Result<()> {
    tx.prepare_cached(
        "UPDATE sessions SET launch_unit = ?3 \
         WHERE id = ?1 AND launch_gen = ?2 AND launch_unit IS NULL",
    )?
    .execute(params![id, launch_gen, unit])?;
    Ok(())
}

/// The id of the session that uses exactly this title in `group` (`None`:
/// among the ungrouped sessions), if any.
pub(crate) fn title_holder_tx(
    conn: &Connection,
    group: Option<&str>,
    title: &str,
) -> Result<Option<String>> {
    Ok(conn
        .prepare_cached(
            "SELECT id FROM sessions WHERE COALESCE(group_name, '') = COALESCE(?1, '') \
             AND title = ?2",
        )?
        .query_row(params![group, title], |r| r.get(0))
        .optional()?)
}

/// A session's title and group (None if there is no such session).
fn title_and_group_tx(conn: &Connection, id: &str) -> Result<Option<(String, Option<String>)>> {
    Ok(conn
        .prepare_cached("SELECT title, group_name FROM sessions WHERE id = ?1")?
        .query_row([id], |r| Ok((r.get(0)?, r.get(1)?)))
        .optional()?)
}

/// Insert a session row (creating its group) and log a `created` event.
pub(crate) fn insert_session_tx(tx: &Transaction<'_>, s: &Session) -> Result<()> {
    if let Some(g) = &s.group {
        ensure_group_tx(tx, g, s.created_at)?;
    }
    tx.execute(
        &format!(
            "INSERT INTO sessions ({SESSION_COLS}) VALUES \
             (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,\
             ?20,?21,?22,?23,?24,?25,?26,?27,?28,?29,?30)"
        ),
        params![
            s.id,
            s.title,
            s.path,
            s.group,
            s.tool.as_str(),
            s.account,
            s.status.as_str(),
            s.status_source.as_str(),
            s.status_detail,
            s.status_updated_at,
            s.status_rev,
            s.tmux_session,
            s.tool_session_id,
            s.tool_resumable,
            s.parent_id,
            s.created_at,
            s.last_activity_at,
            s.archived_at,
            s.launch_gen,
            s.desired_running,
            s.ended_gen,
            s.started_at,
            s.launch_boot_id,
            s.launch_server_start,
            s.launch_unit,
            s.launch_server_unit,
            s.launch_pane_id,
            s.launch_pane_pid,
            s.launch_pane_start,
            s.fork_from,
        ],
    )?;
    insert_event_tx(tx, Some(&s.id), "created", Some(&s.title), s.created_at)?;
    Ok(())
}

pub(crate) fn ensure_group_tx(tx: &Transaction<'_>, name: &str, now: i64) -> Result<()> {
    tx.execute(
        "INSERT INTO groups(name, sort_order, collapsed, created_at) \
         VALUES (?1, (SELECT COALESCE(MAX(sort_order), 0) + 1 FROM groups), 0, ?2) \
         ON CONFLICT(name) DO NOTHING",
        params![name, now],
    )?;
    Ok(())
}

pub(crate) fn set_status_tx(
    tx: &Transaction<'_>,
    id: &str,
    status: Status,
    source: StatusSource,
    detail: Option<&str>,
    now: i64,
) -> Result<bool> {
    let n = tx.execute(
        "UPDATE sessions SET status = ?2, status_source = ?3, status_detail = ?4, \
         status_updated_at = ?5, status_rev = status_rev + 1 WHERE id = ?1",
        params![id, status.as_str(), source.as_str(), detail, now],
    )?;
    if n > 0 {
        insert_event_tx(tx, Some(id), &format!("status:{status}"), detail, now)?;
    }
    Ok(n > 0)
}

pub(crate) fn insert_event_tx(
    tx: &Transaction<'_>,
    session_id: Option<&str>,
    kind: &str,
    detail: Option<&str>,
    now: i64,
) -> Result<()> {
    tx.prepare_cached(
        "INSERT INTO events(session_id, kind, detail, created_at) VALUES (?1, ?2, ?3, ?4)",
    )?
    .execute(params![session_id, kind, detail, now])?;
    Ok(())
}

pub(crate) fn insert_inbox_tx(
    tx: &Transaction<'_>,
    to: &str,
    from: Option<&str>,
    kind: &str,
    body: &str,
    now: i64,
) -> Result<()> {
    insert_inbox_notice_tx(tx, to, from, kind, body, None, now)
}

/// Insert an inbox item with its one-line `notice` (what a wake types into
/// the recipient's pane after `[agent-swarm from:<sender>]`).
pub(crate) fn insert_inbox_notice_tx(
    tx: &Transaction<'_>,
    to: &str,
    from: Option<&str>,
    kind: &str,
    body: &str,
    notice: Option<&str>,
    now: i64,
) -> Result<()> {
    tx.prepare_cached(
        "INSERT INTO inbox(session_id, from_session_id, kind, body, notice, created_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?
    .execute(params![to, from, kind, body, notice, now])?;
    Ok(())
}

pub(crate) fn merge_metrics_tx(
    tx: &Transaction<'_>,
    rows: &[(String, perf::Agg)],
    now: i64,
) -> Result<()> {
    for (name, a) in rows {
        let existing: Option<f64> = tx
            .query_row("SELECT ewma_us FROM metrics WHERE name = ?1", [name], |r| {
                r.get(0)
            })
            .optional()?;
        let ewma = perf::merge_ewma(existing, a);
        tx.prepare_cached(
            "INSERT INTO metrics(name, count, total_us, max_us, last_us, ewma_us, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
             ON CONFLICT(name) DO UPDATE SET count = count + excluded.count, \
             total_us = total_us + excluded.total_us, max_us = MAX(max_us, excluded.max_us), \
             last_us = excluded.last_us, ewma_us = excluded.ewma_us, updated_at = excluded.updated_at",
        )?
        .execute(params![
            name,
            i64::try_from(a.count).unwrap_or(i64::MAX),
            i64::try_from(a.total_us).unwrap_or(i64::MAX),
            i64::try_from(a.max_us).unwrap_or(i64::MAX),
            i64::try_from(a.last_us).unwrap_or(i64::MAX),
            ewma,
            now
        ])?;
    }
    Ok(())
}

fn select_inbox(conn: &Connection, session_id: &str) -> Result<Vec<InboxItem>> {
    let mut stmt = conn.prepare_cached(
        "SELECT id, session_id, from_session_id, kind, body, created_at FROM inbox \
         WHERE session_id = ?1 ORDER BY id",
    )?;
    let rows = stmt
        .query_map([session_id], |r| {
            Ok(InboxItem {
                id: r.get(0)?,
                session_id: r.get(1)?,
                from_session_id: r.get(2)?,
                kind: r.get(3)?,
                body: r.get(4)?,
                created_at: r.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn row_to_session(r: &Row<'_>) -> rusqlite::Result<Session> {
    let tool: String = r.get(4)?;
    let status: String = r.get(6)?;
    let source: String = r.get(7)?;
    Ok(Session {
        id: r.get(0)?,
        title: r.get(1)?,
        path: r.get(2)?,
        group: r.get(3)?,
        tool: Tool::from_stored(&tool),
        account: r.get(5)?,
        // Unknown values (from a newer binary) degrade instead of failing.
        status: status.parse().unwrap_or(Status::Error),
        status_source: source.parse().unwrap_or(StatusSource::System),
        status_detail: r.get(8)?,
        status_updated_at: r.get(9)?,
        status_rev: r.get(10)?,
        tmux_session: r.get(11)?,
        tool_session_id: r.get(12)?,
        tool_resumable: r.get(13)?,
        parent_id: r.get(14)?,
        created_at: r.get(15)?,
        last_activity_at: r.get(16)?,
        archived_at: r.get(17)?,
        launch_gen: r.get(18)?,
        desired_running: r.get(19)?,
        ended_gen: r.get(20)?,
        started_at: r.get(21)?,
        launch_boot_id: r.get(22)?,
        launch_server_start: r.get(23)?,
        launch_unit: r.get(24)?,
        launch_server_unit: r.get(25)?,
        launch_pane_id: r.get(26)?,
        launch_pane_pid: r.get(27)?,
        launch_pane_start: r.get(28)?,
        fork_from: r.get(29)?,
    })
}

fn row_to_death(r: &Row<'_>) -> rusqlite::Result<DeathRecord> {
    let cause: String = r.get(3)?;
    Ok(DeathRecord {
        id: r.get(0)?,
        session_id: r.get(1)?,
        launch_gen: r.get(2)?,
        // Unknown causes (from a newer binary) degrade to a non-zero exit.
        cause: Cause::parse(&cause).unwrap_or(Cause::ExitCode),
        exit_status: r.get(4)?,
        exit_signal: r.get(5)?,
        started_at: r.get(6)?,
        died_at: r.get(7)?,
        detected_at: r.get(8)?,
        uptime_ms: r.get(9)?,
        fast: r.get(10)?,
        summary: r.get(11)?,
        tail: r.get(12)?,
        unit: r.get(13)?,
        server_unit: r.get(14)?,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::core::util::now_ms;

    pub(crate) fn sample(id: &str, title: &str) -> Session {
        Session {
            id: id.to_string(),
            title: title.to_string(),
            path: "/tmp".into(),
            group: None,
            tool: Tool::Shell,
            account: None,
            status: Status::Stopped,
            status_source: StatusSource::System,
            status_detail: None,
            status_updated_at: 1,
            status_rev: 0,
            tmux_session: format!("as-{id}"),
            tool_session_id: None,
            tool_resumable: false,
            parent_id: None,
            created_at: 1,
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

    /// A schema-v2 database exactly as the previous release left it, with
    /// rows in every interesting state (imported, live, errored, archived).
    fn v2_fixture(p: &Path) {
        let conn = Connection::open(p).unwrap();
        conn.execute_batch(MIGRATIONS[0]).unwrap();
        conn.execute_batch(MIGRATIONS[1]).unwrap();
        conn.pragma_update(None, "user_version", 2).unwrap();
        conn.execute(
            "INSERT INTO groups(name, sort_order, collapsed, created_at) VALUES ('work', 1, 1, 5)",
            [],
        )
        .unwrap();
        type Row<'a> = (&'a str, &'a str, &'a str, i64, Option<i64>, Option<&'a str>);
        let rows: [Row<'_>; 5] = [
            ("i1", "imported", "stopped", 0, None, Some("agent-deck:abc")),
            ("l1", "live", "running", 3, None, None),
            ("w1", "waiting", "waiting", 1, None, None),
            ("e1", "crashed", "error", 2, None, None),
            ("a1", "archived", "stopped", 4, Some(99), None),
        ];
        for (id, title, status, launch_gen, archived, imported) in rows {
            conn.execute(
                "INSERT INTO sessions (id, title, path, group_name, tool, account, status, \
                 status_source, status_detail, status_updated_at, status_rev, tmux_session, \
                 tool_session_id, tool_resumable, parent_id, created_at, last_activity_at, \
                 archived_at, launch_gen, imported_from) \
                 VALUES (?1, ?2, '/tmp', 'work', 'claude', NULL, ?3, 'hook', 'd', 7, 11, \
                 'as-' || ?1, 'conv-' || ?1, 1, NULL, 3, 9, ?4, ?5, ?6)",
                params![id, title, status, archived, launch_gen, imported],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO inbox(session_id, from_session_id, kind, body, created_at, notice) \
             VALUES ('l1', 'w1', 'done', 'b', 1, 'n')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO events(session_id, kind, detail, created_at) VALUES ('l1', 'x', 'y', 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO meta(key, value) VALUES ('last_gc_at', '42')",
            [],
        )
        .unwrap();
    }

    #[test]
    fn v2_database_migrates_to_v3_losslessly() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("v2.db");
        v2_fixture(&p);
        let before: Vec<(String, String, String, i64, i64)> = {
            let conn = Connection::open(&p).unwrap();
            let mut st = conn
                .prepare(
                    "SELECT id, title, status, status_rev, launch_gen FROM sessions ORDER BY id",
                )
                .unwrap();
            st.query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
        };
        // A read-only open (doctor) of the old schema reads the same values
        // the migration will compute, without migrating.
        {
            let ro = Db::open_read_only(&p).unwrap();
            assert_eq!(ro.schema(), 2);
            assert!(!ro.has_deaths());
            let l1 = ro.get_session("l1").unwrap().unwrap();
            assert!(l1.desired_running && l1.launch_open());
            assert!(ro.deaths_for("l1", 5).unwrap().is_empty());
            assert!(ro.last_deaths().unwrap().is_empty());
        }
        let db = Db::open(&p).unwrap();
        assert_eq!(db.schema_version().unwrap(), SCHEMA_VERSION); // v2 -> current (v5)
        assert!(db.has_deaths());
        let all = db.list_sessions(true).unwrap();
        let after: Vec<(String, String, String, i64, i64)> = {
            let mut v: Vec<_> = all
                .iter()
                .map(|s| {
                    (
                        s.id.clone(),
                        s.title.clone(),
                        s.status.as_str().to_string(),
                        s.status_rev,
                        s.launch_gen,
                    )
                })
                .collect();
            v.sort();
            v
        };
        assert_eq!(before, after, "no row or value may change");
        let get = |id: &str| db.get_session(id).unwrap().unwrap();
        // live statuses: meant to run, launch still open
        for id in ["l1", "w1"] {
            let s = get(id);
            assert!(s.desired_running, "{id}");
            assert!(s.launch_open(), "{id}");
            assert_eq!(s.ended_gen, s.launch_gen - 1);
        }
        // everything else: closed, not meant to run
        for id in ["i1", "e1", "a1"] {
            let s = get(id);
            assert!(!s.desired_running, "{id}");
            assert!(!s.launch_open(), "{id}");
        }
        let l1 = get("l1");
        assert_eq!(l1.tool_session_id.as_deref(), Some("conv-l1"));
        assert!(l1.tool_resumable);
        assert_eq!(l1.group.as_deref(), Some("work"));
        assert_eq!(l1.started_at, None);
        assert_eq!(
            db.imported_from("i1").unwrap().as_deref(),
            Some("agent-deck:abc")
        );
        assert_eq!(get("a1").archived_at, Some(99));
        assert_eq!(db.peek_inbox("l1").unwrap().len(), 1);
        assert_eq!(db.count_events("l1", "x").unwrap(), 1);
        assert_eq!(db.get_meta("last_gc_at").unwrap().as_deref(), Some("42"));
        assert!(db.list_groups().unwrap()[0].collapsed);
        assert_eq!(db.quick_check().unwrap(), "ok");
        // the new table works and cascades with its session
        let v = crate::core::death::classify(
            &crate::core::death::PaneEnd::Missing {
                server_running: false,
                server_start_s: None,
                with_others: true,
            },
            &crate::core::death::LaunchFacts::default(),
            None,
            1_000,
        );
        assert!(
            db.record_death(
                &NewDeath {
                    session_id: "l1",
                    launch_gen: 3,
                    verdict: &v,
                    started_at: None,
                    detected_at: 1_000,
                    tail: Some("t"),
                    unit: Some("tmux-spawn-x.scope"),
                    server_unit: None,
                    set_status: true,
                },
                Some(l1.status_rev),
            )
            .unwrap()
        );
        let l1 = get("l1");
        assert_eq!(l1.status, Status::Stopped);
        assert!(l1.desired_running, "a server death keeps it recoverable");
        assert!(!l1.launch_open());
        assert_eq!(
            db.last_deaths().unwrap()["l1"].unit.as_deref(),
            Some("tmux-spawn-x.scope")
        );
        db.delete_session("l1", 2).unwrap();
        assert!(db.deaths_for("l1", 5).unwrap().is_empty());
        // migrating again is a no-op
        drop(db);
        assert_eq!(
            Db::open(&p).unwrap().schema_version().unwrap(),
            SCHEMA_VERSION
        );
    }

    #[test]
    fn migrations_apply_and_are_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.db");
        let db = Db::open(&p).unwrap();
        assert_eq!(db.schema_version().unwrap(), SCHEMA_VERSION);
        drop(db);
        let db = Db::open(&p).unwrap();
        assert_eq!(db.schema_version().unwrap(), SCHEMA_VERSION);
        let mode: String = db
            .conn()
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        let fk: i64 = db
            .conn()
            .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
            .unwrap();
        assert_eq!(fk, 1);
        assert_eq!(db.quick_check().unwrap(), "ok");
    }

    #[test]
    fn newer_schema_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.db");
        {
            let db = Db::open(&p).unwrap();
            db.conn()
                .pragma_update(None, "user_version", SCHEMA_VERSION + 5)
                .unwrap();
        }
        match Db::open(&p) {
            Err(Error::SchemaTooNew { found, .. }) => assert_eq!(found, SCHEMA_VERSION + 5),
            other => panic!("expected SchemaTooNew, got {other:?}"),
        }
    }

    #[test]
    fn session_crud_and_cas() {
        let db = Db::open_in_memory().unwrap();
        let mut s = sample("id-1", "one");
        s.group = Some("g".into());
        db.insert_session(&s).unwrap();
        assert!(db.group_exists("g").unwrap());
        let got = db.get_session("id-1").unwrap().unwrap();
        assert_eq!(got, s);

        assert!(
            db.set_status_if_rev("id-1", 0, Status::Running, StatusSource::Tmux, None, 5)
                .unwrap()
        );
        // stale rev -> no-op
        assert!(
            !db.set_status_if_rev("id-1", 0, Status::Idle, StatusSource::Tmux, None, 6)
                .unwrap()
        );
        let got = db.get_session("id-1").unwrap().unwrap();
        assert_eq!(got.status, Status::Running);
        assert_eq!(got.status_rev, 1);
        assert_eq!(db.count_events("id-1", "status:running").unwrap(), 1);

        assert!(db.rename_session("id-1", "uno").unwrap());
        assert!(db.set_session_group("id-1", None, 7).unwrap());
        let got = db.get_session("id-1").unwrap().unwrap();
        assert_eq!(got.title, "uno");
        assert_eq!(got.group, None);
        assert!(db.delete_session("id-1", 8).unwrap());
        assert!(db.get_session("id-1").unwrap().is_none());
        assert!(!db.delete_session("id-1", 9).unwrap());
    }

    #[test]
    fn groups_and_fk_behaviour() {
        let db = Db::open_in_memory().unwrap();
        let mut s = sample("a", "a");
        s.group = Some("work".into());
        db.insert_session(&s).unwrap();
        let mut child = sample("b", "b");
        child.parent_id = Some("a".into());
        db.insert_session(&child).unwrap();
        db.push_inbox("a", Some("b"), "done", "ok", 1).unwrap();

        let groups = db.list_groups().unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].session_count, 1);
        assert!(db.delete_group("work").unwrap());
        assert_eq!(db.get_session("a").unwrap().unwrap().group, None);

        assert_eq!(db.children_of("a").unwrap().len(), 1);
        db.delete_session("a", 2).unwrap();
        // child unlinked, inbox cascaded
        assert_eq!(db.get_session("b").unwrap().unwrap().parent_id, None);
        let n: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM inbox", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0);
    }

    #[test]
    fn inbox_drain_is_destructive() {
        let db = Db::open_in_memory().unwrap();
        db.insert_session(&sample("p", "p")).unwrap();
        db.push_inbox("p", None, "done", "one", 1).unwrap();
        db.push_inbox("p", None, "error", "two", 2).unwrap();
        assert_eq!(db.peek_inbox("p").unwrap().len(), 2);
        let items = db.drain_inbox("p").unwrap();
        assert_eq!(
            items.iter().map(|i| i.body.as_str()).collect::<Vec<_>>(),
            vec!["one", "two"]
        );
        assert!(db.drain_inbox("p").unwrap().is_empty());
    }

    #[test]
    fn events_prune_and_meta() {
        let db = Db::open_in_memory().unwrap();
        for i in 0..20 {
            db.add_event(None, "x", None, i).unwrap();
        }
        assert_eq!(db.prune_events(5).unwrap(), 15);
        assert_eq!(db.event_count().unwrap(), 5);
        assert_eq!(db.list_events(None, 3).unwrap().len(), 3);
        db.set_meta("k", "v").unwrap();
        db.set_meta("k", "w").unwrap();
        assert_eq!(db.get_meta("k").unwrap().as_deref(), Some("w"));
    }

    #[test]
    fn meta_moves_to_another_key() {
        let db = Db::open_in_memory().unwrap();
        db.set_meta("tui.host.a", "A").unwrap();
        db.set_meta("tui.host.b", "B").unwrap();
        db.set_meta("other", "O").unwrap();
        // moved, replacing what was there
        assert!(db.move_meta("tui.host.a", "tui.host.b").unwrap());
        assert_eq!(db.get_meta("tui.host.a").unwrap(), None);
        assert_eq!(db.get_meta("tui.host.b").unwrap().as_deref(), Some("A"));
        // nothing to move: the target is cleared (no stale value stays)
        db.set_meta("tui.host.c", "stale").unwrap();
        assert!(!db.move_meta("tui.host.none", "tui.host.c").unwrap());
        assert_eq!(db.get_meta("tui.host.c").unwrap(), None);
        // onto itself: kept
        assert!(db.move_meta("tui.host.b", "tui.host.b").unwrap());
        assert_eq!(db.get_meta("tui.host.b").unwrap().as_deref(), Some("A"));
        assert_eq!(db.get_meta("other").unwrap().as_deref(), Some("O"));
    }

    /// Many threads, each with its own connection, writing concurrently:
    /// no SQLITE_BUSY errors may escape and no update may be lost.
    #[test]
    fn concurrent_writers_threads() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("c.db");
        {
            let db = Db::open(&p).unwrap();
            db.insert_session(&sample("s", "s")).unwrap();
        }
        let threads = 8;
        let per = 50;
        let handles: Vec<_> = (0..threads)
            .map(|t| {
                let p = p.clone();
                std::thread::spawn(move || {
                    let db = Db::open(&p).unwrap();
                    for i in 0..per {
                        let st = if (t + i) % 2 == 0 {
                            Status::Running
                        } else {
                            Status::Idle
                        };
                        db.set_status("s", st, StatusSource::Hook, None, now_ms())
                            .unwrap();
                        db.push_inbox("s", None, "x", &format!("{t}-{i}"), now_ms())
                            .unwrap();
                        let _ = db.list_sessions(false).unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let db = Db::open(&p).unwrap();
        let s = db.get_session("s").unwrap().unwrap();
        assert_eq!(s.status_rev, (threads * per) as i64);
        assert_eq!(db.peek_inbox("s").unwrap().len(), threads * per);
    }

    #[test]
    fn v1_database_with_duplicate_titles_migrates_to_unique_titles() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("v1.db");
        {
            // Build a v1 store by hand, with the duplicate titles the old
            // check-then-insert race could leave behind.
            let conn = Connection::open(&p).unwrap();
            conn.execute_batch(MIGRATIONS[0]).unwrap();
            conn.pragma_update(None, "user_version", 1).unwrap();
            for (id, title) in [("a1", "dup"), ("a2", "dup"), ("a3", "other")] {
                conn.execute(
                    "INSERT INTO sessions (id, title, path, tool, status, status_source, \
                     status_updated_at, tmux_session, created_at) \
                     VALUES (?1, ?2, '/tmp', 'shell', 'stopped', 'system', 1, ?1, 1)",
                    params![id, title],
                )
                .unwrap();
            }
        }
        let db = Db::open(&p).unwrap();
        assert_eq!(db.schema_version().unwrap(), SCHEMA_VERSION);
        let titles: Vec<String> = db
            .list_sessions(true)
            .unwrap()
            .into_iter()
            .map(|s| s.title)
            .collect();
        assert!(titles.contains(&"dup".to_string()), "{titles:?}");
        assert!(titles.contains(&"dup [a2]".to_string()), "{titles:?}");
        assert!(titles.contains(&"other".to_string()), "{titles:?}");
        assert!(db.has_column("sessions", "imported_from").unwrap());
        assert!(db.has_column("inbox", "woke_at").unwrap());
        // the index now rejects duplicates with a friendly error
        let err = db.insert_session(&sample("a4", "dup")).unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");
        let err = db.rename_session("a3", "dup").unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");
    }

    /// Every row of every table (and every index), as text.
    fn dump_all(conn: &Connection) -> Vec<String> {
        let mut out = Vec::new();
        let objects: Vec<(String, String, Option<String>)> = conn
            .prepare("SELECT type, name, sql FROM sqlite_master ORDER BY type, name")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        for (kind, name, sql) in objects {
            out.push(format!("{kind} {name}: {}", sql.unwrap_or_default()));
            if kind != "table" {
                continue;
            }
            let mut st = conn
                .prepare(&format!("SELECT * FROM \"{name}\" ORDER BY rowid"))
                .unwrap();
            let n = st.column_count();
            let rows: Vec<String> = st
                .query_map([], |r| {
                    let mut v = Vec::new();
                    for i in 0..n {
                        v.push(format!("{:?}", r.get::<_, rusqlite::types::Value>(i)?));
                    }
                    Ok(v.join("|"))
                })
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            out.extend(rows.into_iter().map(|r| format!("  {name}: {r}")));
        }
        out
    }

    /// A schema-v4 database as the previous release left it: globally
    /// unique titles, sessions in two groups and ungrouped, imported, live,
    /// archived, with inbox items, events, a death record and meta.
    fn v4_fixture(p: &Path) {
        let conn = Connection::open(p).unwrap();
        for sql in &MIGRATIONS[..4] {
            conn.execute_batch(sql).unwrap();
        }
        conn.pragma_update(None, "user_version", 4).unwrap();
        conn.execute_batch(
            "INSERT INTO groups(name, sort_order, collapsed, created_at) VALUES \
             ('work', 1, 1, 5), ('play', 2, 0, 6);",
        )
        .unwrap();
        type Row<'a> = (&'a str, &'a str, Option<&'a str>, &'a str, Option<&'a str>);
        let rows: [Row<'_>; 5] = [
            ("w1", "shell", Some("work"), "idle", None),
            (
                "p1",
                "shell-dddd",
                Some("play"),
                "stopped",
                Some("agent-deck:dddd"),
            ),
            ("u1", "shell-eeee", None, "stopped", Some("agent-deck:eeee")),
            ("p2", "docs", Some("play"), "running", None),
            ("u2", "alpha", None, "error", None),
        ];
        for (id, title, group, status, imported) in rows {
            conn.execute(
                "INSERT INTO sessions (id, title, path, group_name, tool, status, status_source, \
                 status_updated_at, tmux_session, created_at, launch_gen, desired_running, \
                 ended_gen, imported_from, launch_pane_id) \
                 VALUES (?1, ?2, '/tmp', ?3, 'shell', ?4, 'tmux', 7, 'as-' || ?1, 3, 2, 1, 1, ?5, \
                 '%' || ?1)",
                params![id, title, group, status, imported],
            )
            .unwrap();
        }
        conn.execute_batch(
            "UPDATE sessions SET archived_at = 99 WHERE id = 'u2';
             INSERT INTO inbox(session_id, from_session_id, kind, body, created_at, notice)
                 VALUES ('w1', 'p2', 'done', 'b', 1, 'n');
             INSERT INTO events(session_id, kind, detail, created_at) VALUES ('w1', 'x', 'y', 1);
             INSERT INTO session_deaths(session_id, launch_gen, cause, detected_at, summary)
                 VALUES ('u2', 2, 'exit_code', 5, 'exit 1');
             INSERT INTO meta(key, value) VALUES ('last_gc_at', '42');",
        )
        .unwrap();
    }

    #[test]
    fn v4_database_migrates_to_v5_keeping_every_row() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("v4.db");
        v4_fixture(&p);
        let rows = |dump: &[String]| -> Vec<String> {
            dump.iter()
                .filter(|l| l.starts_with("  "))
                .cloned()
                .collect()
        };
        let before = dump_all(&Connection::open(&p).unwrap());
        assert!(
            before
                .iter()
                .any(|l| l.starts_with("index sessions_title:"))
        );
        // doctor reads v4 as is
        {
            let ro = Db::open_read_only(&p).unwrap();
            assert_eq!(ro.schema(), 4);
            assert_eq!(ro.list_sessions(true).unwrap().len(), 5);
        }
        let db = Db::open(&p).unwrap();
        assert_eq!(db.schema_version().unwrap(), SCHEMA_VERSION); // v4 -> current (v6)
        let after = dump_all(db.conn());
        assert_eq!(
            without_v6_column(&rows(&after)),
            rows(&before),
            "no row may change"
        );
        assert!(!after.iter().any(|l| l.starts_with("index sessions_title:")));
        assert!(
            after
                .iter()
                .any(|l| l.starts_with("index sessions_group_title:")
                    && l.contains("COALESCE(group_name, '')")),
            "{after:#?}"
        );
        assert_eq!(db.quick_check().unwrap(), "ok");
        // the old suffixed title can now go back to "shell" in its group,
        // but "shell" stays unique within work
        assert!(db.rename_session("p1", "shell").unwrap());
        assert!(db.rename_session("u1", "shell").unwrap());
        let err = db.insert_session(&{
            let mut s = sample("w2", "shell");
            s.group = Some("work".into());
            s
        });
        assert!(
            err.unwrap_err()
                .to_string()
                .contains("a session titled 'shell' already exists in group 'work'")
        );
        // re-opening (and re-running the v5 statements) changes nothing
        drop(db);
        let first = dump_all(&Connection::open(&p).unwrap());
        drop(Db::open(&p).unwrap());
        let c = Connection::open(&p).unwrap();
        c.execute_batch(MIGRATIONS[4]).unwrap();
        assert_eq!(dump_all(&c), first);
    }

    #[test]
    fn a_failing_v5_migration_leaves_the_v4_store_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("v4.db");
        v4_fixture(&p);
        // a table squatting on the new index's name makes the step fail
        // after the old index was dropped: all of it must roll back
        Connection::open(&p)
            .unwrap()
            .execute_batch("CREATE TABLE sessions_group_title (x);")
            .unwrap();
        let before = dump_all(&Connection::open(&p).unwrap());
        assert!(Db::open(&p).is_err());
        let c = Connection::open(&p).unwrap();
        assert_eq!(dump_all(&c), before);
        let v: i64 = c
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, 4);
    }

    /// Session rows of a dump without the v6 column (`fork_from`, the last
    /// one), which migrating an older store adds as NULL to every row.
    fn without_v6_column(rows: &[String]) -> Vec<String> {
        rows.iter()
            .map(|l| match l.strip_prefix("  sessions: ") {
                Some(r) => format!(
                    "  sessions: {}",
                    r.strip_suffix("|Null")
                        .unwrap_or_else(|| panic!("fork_from is not NULL: {l}"))
                ),
                None => l.clone(),
            })
            .collect()
    }

    const CONV: &str = "0a1b2c3d-1111-4222-8333-444455556666";

    /// A schema-v5 database as the previous release left it: the v4
    /// fixture's rows (titles unique per group now), plus a Claude session
    /// with a resumable conversation sharing a title with another group's.
    fn v5_fixture(p: &Path) {
        v4_fixture(p);
        let conn = Connection::open(p).unwrap();
        conn.execute_batch(MIGRATIONS[4]).unwrap();
        conn.pragma_update(None, "user_version", 5).unwrap();
        conn.execute(
            "INSERT INTO sessions (id, title, path, group_name, tool, status, status_source, \
             status_updated_at, tmux_session, created_at, tool_session_id, tool_resumable) \
             VALUES ('c1', 'shell', '/tmp', 'play', 'claude', 'idle', 'hook', 8, 'as-c1', 4, ?1, 1)",
            [CONV],
        )
        .unwrap();
    }

    #[test]
    fn v5_database_migrates_to_v6_keeping_every_row() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("v5.db");
        v5_fixture(&p);
        let rows = |dump: &[String]| -> Vec<String> {
            dump.iter()
                .filter(|l| l.starts_with("  "))
                .cloned()
                .collect()
        };
        let before = dump_all(&Connection::open(&p).unwrap());
        // doctor reads v5 as is: no fork pending anywhere
        {
            let ro = Db::open_read_only(&p).unwrap();
            assert_eq!(ro.schema(), 5);
            let all = ro.list_sessions(true).unwrap();
            assert_eq!(all.len(), 6);
            assert!(all.iter().all(|s| s.fork_from.is_none()));
        }
        let db = Db::open(&p).unwrap();
        assert_eq!(db.schema_version().unwrap(), 6);
        assert!(db.has_column("sessions", "fork_from").unwrap());
        let after = dump_all(db.conn());
        assert_eq!(
            without_v6_column(&rows(&after)),
            rows(&before),
            "no row may change"
        );
        assert_eq!(db.quick_check().unwrap(), "ok");
        let c1 = db.get_session("c1").unwrap().unwrap();
        assert_eq!(c1.fork_from, None);
        assert_eq!(c1.tool_session_id.as_deref(), Some(CONV));
        assert!(c1.tool_resumable);
        // the new column round-trips
        let mut fork = sample("f1", "shell-fork");
        fork.tool = Tool::Claude;
        fork.group = Some("play".into());
        fork.fork_from = Some(CONV.into());
        db.insert_session(&fork).unwrap();
        assert_eq!(db.get_session("f1").unwrap().unwrap(), fork);
        // opening again migrates nothing
        drop(db);
        let first = dump_all(&Connection::open(&p).unwrap());
        drop(Db::open(&p).unwrap());
        assert_eq!(dump_all(&Connection::open(&p).unwrap()), first);
    }

    /// The v6 step fails (a squatter has its column name): the migration
    /// rolls back as a whole, from v5 and from v4 (whose v5 step had
    /// succeeded inside the same transaction).
    #[test]
    fn a_failing_v6_migration_leaves_the_older_store_untouched() {
        for (version, fixture) in [(5, v5_fixture as fn(&Path)), (4, v4_fixture)] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join("old.db");
            fixture(&p);
            Connection::open(&p)
                .unwrap()
                .execute_batch("ALTER TABLE sessions ADD COLUMN fork_from INTEGER;")
                .unwrap();
            let before = dump_all(&Connection::open(&p).unwrap());
            let err = Db::open(&p).unwrap_err().to_string();
            assert!(err.contains("fork_from"), "v{version}: {err}");
            let c = Connection::open(&p).unwrap();
            assert_eq!(dump_all(&c), before, "v{version}");
            let v: i64 = c
                .query_row("PRAGMA user_version", [], |r| r.get(0))
                .unwrap();
            assert_eq!(v, version);
        }
    }

    fn in_group(id: &str, title: &str, group: Option<&str>) -> Session {
        let mut s = sample(id, title);
        s.group = group.map(str::to_string);
        s
    }

    #[test]
    fn titles_are_unique_per_group() {
        let db = Db::open_in_memory().unwrap();
        for (id, g) in [("a", Some("a")), ("b", Some("b")), ("u", None)] {
            db.insert_session(&in_group(id, "shell", g)).unwrap();
        }
        let msg = |r: Result<()>| r.unwrap_err().to_string();
        assert_eq!(
            msg(db.insert_session(&in_group("a2", "shell", Some("a")))),
            "a session titled 'shell' already exists in group 'a'"
        );
        assert_eq!(
            msg(db.insert_session(&in_group("u2", "shell", None))),
            "a session titled 'shell' already exists among the ungrouped sessions"
        );
        // de-duplication of defaulted titles looks at the group only
        let t = db
            .insert_session_titled(in_group("c", "shell", Some("c")), true)
            .unwrap();
        assert_eq!(t.title, "shell");
        let t = db
            .insert_session_titled(in_group("c2", "shell", Some("c")), true)
            .unwrap();
        assert_eq!(t.title, "shell-2");
        let e = db
            .insert_session_titled(in_group("c3", "shell", Some("c")), false)
            .unwrap_err();
        assert!(e.to_string().contains("in group 'c'"), "{e}");

        // rename: free in its group is fine, taken in its group is refused
        db.insert_session(&in_group("a3", "docs", Some("a")))
            .unwrap();
        db.insert_session(&in_group("u3", "docs", None)).unwrap();
        let e = db.rename_session("a3", "shell").unwrap_err();
        assert_eq!(
            e.to_string(),
            "a session titled 'shell' already exists in group 'a'"
        );
        let e = db.rename_session("u3", "shell").unwrap_err();
        assert!(
            e.to_string().contains("among the ungrouped sessions"),
            "{e}"
        );
        assert!(db.rename_session("a", "shell").unwrap(), "its own title");
        assert!(db.rename_session("a3", "docs-a").unwrap());
        assert!(!db.rename_session("nope", "x").unwrap());

        // move: refused when the target group (or ungrouped) has the title
        let e = db.set_session_group("a", Some("b"), 1).unwrap_err();
        assert_eq!(
            e.to_string(),
            "cannot move 'shell': a session titled 'shell' already exists in group 'b'; \
             rename one of them first"
        );
        let e = db.set_session_group("a", None, 1).unwrap_err();
        assert!(
            e.to_string()
                .contains("already exists among the ungrouped sessions"),
            "{e}"
        );
        let e = db.set_session_group("b", Some("c"), 1).unwrap_err();
        assert!(e.to_string().contains("in group 'c'"), "{e}");
        assert_eq!(
            db.get_session("a").unwrap().unwrap().group.as_deref(),
            Some("a")
        );
        // into its own group, or a group without that title: fine
        assert!(db.set_session_group("a", Some("a"), 1).unwrap());
        assert!(db.set_session_group("a3", Some("b"), 1).unwrap());
        assert!(db.set_session_group("u3", Some("new"), 1).unwrap());
        assert!(db.group_exists("new").unwrap());
        assert!(db.set_session_group("u3", None, 1).unwrap());
    }

    #[test]
    fn deleting_a_group_never_merges_two_titles_into_the_ungrouped_sessions() {
        let db = Db::open_in_memory().unwrap();
        for (id, title, g) in [
            ("w1", "shell", Some("work")),
            ("w2", "docs", Some("work")),
            ("w3", "api", Some("work")),
            ("u1", "shell", None),
            ("u2", "docs", None),
        ] {
            db.insert_session(&in_group(id, title, g)).unwrap();
        }
        db.set_archived("u2", Some(5)).unwrap(); // archived sessions count too
        let before = db.list_sessions(true).unwrap();
        let e = db.delete_group("work").unwrap_err().to_string();
        assert_eq!(
            e,
            "cannot delete group 'work': its sessions would become ungrouped, but ungrouped \
             sessions already use the title(s) 'docs', 'shell'; rename or move those sessions \
             first"
        );
        assert!(db.group_exists("work").unwrap());
        assert_eq!(db.list_sessions(true).unwrap(), before, "nothing changed");
        db.rename_session("u1", "shell-u").unwrap();
        db.rename_session("w2", "docs-w").unwrap();
        assert!(db.delete_group("work").unwrap());
        let groups: Vec<Option<String>> = db
            .list_sessions(true)
            .unwrap()
            .into_iter()
            .map(|s| s.group)
            .collect();
        assert!(groups.iter().all(Option::is_none), "{groups:?}");
        assert!(!db.delete_group("work").unwrap());
    }

    #[test]
    fn renaming_a_group_carries_its_sessions_and_state() {
        let db = Db::open_in_memory().unwrap();
        for (id, title, g) in [
            ("w1", "shell", Some("work")),
            ("w2", "docs", Some("work")),
            ("p1", "shell", Some("play")),
            ("u1", "shell", None),
        ] {
            db.insert_session(&in_group(id, title, g)).unwrap();
        }
        db.set_archived("w2", Some(5)).unwrap(); // archived sessions follow too
        db.set_group_collapsed("work", true).unwrap();
        let order: Vec<i64> = db
            .list_groups()
            .unwrap()
            .iter()
            .map(|g| g.sort_order)
            .collect();

        assert!(db.rename_group(Some("work"), "job", 1).unwrap());
        let groups = db.list_groups().unwrap();
        let names: Vec<&str> = groups.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(names, ["job", "play"], "renamed in place");
        assert_eq!(
            groups.iter().map(|g| g.sort_order).collect::<Vec<_>>(),
            order
        );
        assert!(groups[0].collapsed);
        assert!(!db.group_exists("work").unwrap());
        for s in db.list_sessions(true).unwrap() {
            let want = match s.id.as_str() {
                "w1" | "w2" => Some("job"),
                "p1" => Some("play"),
                _ => None,
            };
            assert_eq!(s.group.as_deref(), want, "{}", s.id);
        }

        // Onto an existing group: refused, nothing changes.
        let before = db.list_sessions(true).unwrap();
        let e = db
            .rename_group(Some("job"), "play", 1)
            .unwrap_err()
            .to_string();
        assert!(e.contains("a group named 'play' already exists"), "{e}");
        assert_eq!(db.list_sessions(true).unwrap(), before);
        assert!(db.group_exists("job").unwrap());

        assert!(
            db.rename_group(Some("job"), "job", 1).unwrap(),
            "same name: a no-op"
        );
        assert!(db.rename_group(Some("job"), "Job", 1).unwrap(), "case only");
        assert!(!db.rename_group(Some("missing"), "x", 1).unwrap());
        assert!(!db.group_exists("x").unwrap());
    }

    #[test]
    fn naming_the_ungrouped_sessions_moves_them_into_a_new_group() {
        let db = Db::open_in_memory().unwrap();
        for (id, title, g) in [
            ("w1", "shell", Some("work")),
            ("u1", "shell", None),
            ("u2", "docs", None),
        ] {
            db.insert_session(&in_group(id, title, g)).unwrap();
        }
        db.set_archived("u2", Some(5)).unwrap(); // archived sessions follow too
        let e = db.rename_group(None, "work", 1).unwrap_err().to_string();
        assert!(
            e.contains(
                "cannot move the ungrouped sessions to a new group 'work': a group named \
                 'work' already exists"
            ),
            "{e}"
        );
        assert!(db.rename_group(None, "misc", 1).unwrap());
        let names: Vec<String> = db
            .list_groups()
            .unwrap()
            .into_iter()
            .map(|g| g.name)
            .collect();
        assert_eq!(names, ["work", "misc"], "added last");
        for s in db.list_sessions(true).unwrap() {
            let want = if s.id == "w1" { "work" } else { "misc" };
            assert_eq!(s.group.as_deref(), Some(want), "{}", s.id);
        }
        assert!(!db.rename_group(None, "more", 1).unwrap(), "none left");
        assert!(!db.group_exists("more").unwrap());
    }

    #[test]
    fn insert_titled_dedupes_or_rejects() {
        let db = Db::open_in_memory().unwrap();
        let a = db.insert_session_titled(sample("x1", "t"), true).unwrap();
        let b = db.insert_session_titled(sample("x2", "t"), true).unwrap();
        let c = db.insert_session_titled(sample("x3", "t"), true).unwrap();
        assert_eq!(
            (a.title.as_str(), b.title.as_str(), c.title.as_str()),
            ("t", "t-2", "t-3")
        );
        let err = db
            .insert_session_titled(sample("x4", "t"), false)
            .unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");
        assert!(db.get_session("x4").unwrap().is_none());
    }

    #[test]
    fn read_only_open_never_writes() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("ro.db");
        assert!(
            Db::open_read_only(&p).is_err(),
            "missing file must not be created"
        );
        assert!(!p.exists());
        {
            let db = Db::open(&p).unwrap();
            db.insert_session(&sample("r1", "one")).unwrap();
        }
        let ro = Db::open_read_only(&p).unwrap();
        assert_eq!(ro.list_sessions(true).unwrap().len(), 1);
        assert!(ro.set_meta("k", "v").is_err());
        assert!(
            ro.set_status("r1", Status::Running, StatusSource::User, None, 2)
                .is_err()
        );
        drop(ro);
        let db = Db::open(&p).unwrap();
        assert_eq!(
            db.get_session("r1").unwrap().unwrap().status,
            Status::Stopped
        );
        assert_eq!(db.imported_from("r1").unwrap(), None);
    }

    #[test]
    fn wake_claims_are_exclusive() {
        let db = Db::open_in_memory().unwrap();
        db.insert_session(&sample("p", "p")).unwrap();
        db.insert_session(&sample("c", "c")).unwrap();
        db.write(|tx| {
            insert_inbox_notice_tx(tx, "p", Some("c"), "done", "b", Some("done status=ok"), 1)?;
            insert_inbox_tx(tx, "p", None, "x", "no sender", 2)
        })
        .unwrap();
        let pending = db.pending_wakes().unwrap();
        assert_eq!(pending.len(), 1, "items without a sender never wake");
        assert_eq!(pending[0].notice.as_deref(), Some("done status=ok"));
        let ids = [pending[0].id];
        assert_eq!(db.claim_wakes(&ids, 5).unwrap(), ids.to_vec());
        assert!(db.claim_wakes(&ids, 6).unwrap().is_empty());
        assert!(db.pending_wakes().unwrap().is_empty());
        db.unclaim_wakes(&ids).unwrap();
        assert_eq!(db.pending_wakes().unwrap().len(), 1);
    }

    /// Concurrent first-open of a fresh database from many threads must
    /// migrate exactly once.
    #[test]
    fn concurrent_migration() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("m.db");
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let p = p.clone();
                std::thread::spawn(move || Db::open(&p).map(|db| db.schema_version().unwrap()))
            })
            .collect();
        for h in handles {
            assert_eq!(h.join().unwrap().unwrap(), SCHEMA_VERSION);
        }
    }

    #[test]
    fn deduplicated_titles_stay_within_the_limit() {
        assert_eq!(with_suffix("abc", "-2", 200), "abc-2");
        assert_eq!(with_suffix("abcdef", "-12", 5), "ab-12");
        let long = "é".repeat(MAX_TITLE_CHARS);
        let db = Db::open_in_memory().unwrap();
        db.insert_session_titled(sample("a", &long), true).unwrap();
        let b = db.insert_session_titled(sample("b", &long), true).unwrap();
        assert_eq!(b.title.chars().count(), MAX_TITLE_CHARS);
        assert!(b.title.ends_with("é-2"), "{}", b.title);
    }

    /// A database of a newer agent-swarm is refused before anything is
    /// written to it; errors name the file once, without repetitions.
    #[test]
    fn a_too_new_store_is_refused_untouched_and_errors_name_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("new.db");
        {
            let c = Connection::open(&p).unwrap();
            c.execute_batch("CREATE TABLE future (x); PRAGMA user_version = 99;")
                .unwrap();
        }
        let before = std::fs::read(&p).unwrap();
        let e = Db::open(&p).unwrap_err();
        assert!(matches!(e, Error::SchemaTooNew { found: 99, .. }), "{e}");
        assert_eq!(std::fs::read(&p).unwrap(), before);
        let bad = dir.path().join("text.db");
        std::fs::write(&bad, "precious notes, not a database\n").unwrap();
        let msg = Db::open(&bad).unwrap_err().to_string();
        assert!(msg.contains(&bad.display().to_string()), "{msg}");
        assert_eq!(msg.matches("file is not a database").count(), 1, "{msg}");
    }

    /// Read-only opens create no files next to a cleanly closed WAL store,
    /// and an empty (0-byte) store reads as empty.
    #[test]
    fn read_only_opens_create_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("odd ?#%name.db");
        {
            let db = Db::open(&p).unwrap();
            db.insert_session(&sample("a", "one")).unwrap();
        }
        assert!(is_wal_file(&p));
        let files = || -> Vec<String> {
            let mut v: Vec<String> = std::fs::read_dir(dir.path())
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            v.sort();
            v
        };
        let before = files();
        {
            let ro = Db::open_read_only(&p).unwrap();
            assert_eq!(ro.list_sessions(true).unwrap().len(), 1);
            assert!(ro.set_meta("k", "v").is_err());
        }
        assert_eq!(files(), before);
        let empty = dir.path().join("empty.db");
        std::fs::write(&empty, b"").unwrap();
        let ro = Db::open_read_only(&empty).unwrap();
        assert!(ro.list_sessions(true).unwrap().is_empty());
        assert_eq!(std::fs::metadata(&empty).unwrap().len(), 0);
        assert_eq!(
            file_uri(Path::new("/a b/%x?.db"), "immutable=1"),
            "file:/a%20b/%25x%3F.db?immutable=1"
        );
    }
}
