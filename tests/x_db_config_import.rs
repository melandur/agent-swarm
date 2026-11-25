//! Sceptical integration tests for the SQLite store (`core::db`), the config
//! (`core::config`, `core::paths`), the agent-deck importer
//! (`core::agent_deck`) and the Claude hook handler (`agent-swarm hook`).
//!
//! Safety:
//! * every test has private config/data/cache/home/work dirs inside its own
//!   temp dir (removed on drop), `XDG_*` removed and `HOME` pointing into the
//!   temp dir;
//! * `[tmux] binary` is a fake tmux (also first on `PATH` as `tmux`) that
//!   answers `-V` and otherwise says "no server running": no real tmux server
//!   is ever contacted. The socket name is still private and unique, and the
//!   drop guard kills a server on it should anything ever start one;
//! * a guard `claude` first on `PATH` fails loudly; no session is started;
//! * agent-deck databases are synthetic fixtures built here (schema copied
//!   from `tests/import.rs`); no real agent-deck or Claude data is read.
//!
//! Tests marked `#[ignore = "BUG: ..."]` document real defects: they assert
//! the correct behaviour and fail today.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::io::{Read, Write};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use agent_swarm::core::agent_deck::{self, DeckGroup};
use agent_swarm::core::config::{AccountConfig, Config, TEMPLATE, ToolConfig};
use agent_swarm::core::db::{NewDeath, SCHEMA_VERSION};
use agent_swarm::core::death::{self, LaunchFacts, PaneEnd};
use agent_swarm::core::hook::{self, HookEvent};
use agent_swarm::core::identity::{self, DONE_SENTINEL};
use agent_swarm::core::util::expand_tilde;
use agent_swarm::core::{Db, Error, Session, Status, StatusSource, Tool};
use proptest::prelude::*;
use rusqlite::types::Value as Sql;
use rusqlite::{Connection, OpenFlags, params};
use serde_json::{Value, json};

// ===========================================================================
// Harness
// ===========================================================================

const BIN: &str = env!("CARGO_BIN_EXE_agent-swarm");
const CMD_TIMEOUT: Duration = Duration::from_secs(90);
static COUNTER: AtomicUsize = AtomicUsize::new(0);

/// Answers `-V`; every other call is "no server running" (an empty status
/// pass). Logs its argv when `XDB_TMUX_LOG` is set.
const FAKE_TMUX: &str = r#"#!/bin/sh
[ "$1" = "--probe" ] && exit 0
if [ -n "$XDB_TMUX_LOG" ]; then printf '%s\n' "$*" >> "$XDB_TMUX_LOG"; fi
for a in "$@"; do
  if [ "$a" = "-V" ]; then echo "tmux 3.8"; exit 0; fi
done
echo "no server running on /nonexistent/xdb-fake-tmux" >&2
exit 1
"#;

const GUARD_CLAUDE: &str = "#!/bin/sh\n[ \"$1\" = \"--probe\" ] && exit 0\necho 'the real claude must never run in tests' >&2\nexit 97\n";

fn write_exec(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    // ETXTBSY while another test thread is between fork and exec: retry.
    for _ in 0..500 {
        match Command::new(path).arg("--probe").status() {
            Ok(s) if s.success() => return,
            Ok(s) => panic!("probe of {} failed: {s}", path.display()),
            Err(e) if e.raw_os_error() == Some(26) => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => panic!("probe of {}: {e}", path.display()),
        }
    }
    panic!("could not execute {}", path.display());
}

/// Permission checks are meaningless as root.
fn perms_apply() -> bool {
    std::fs::metadata("/proc/self")
        .map(|m| m.uid() != 0)
        .unwrap_or(false)
}

fn mode(p: &Path) -> u32 {
    std::fs::metadata(p).unwrap().permissions().mode() & 0o777
}

struct Out {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    elapsed: Duration,
    what: String,
}

impl Out {
    fn code(&self) -> Option<i32> {
        self.status.code()
    }
    fn so(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
    fn se(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }
    /// Exit 0, nothing on stdout or stderr (what a Claude hook must do).
    fn assert_silent_success(&self, ctx: &str) {
        assert_eq!(
            self.code(),
            Some(0),
            "{ctx}: {} exited {:?}; stderr: {}",
            self.what,
            self.status,
            self.se()
        );
        assert!(
            self.stdout.is_empty(),
            "{ctx}: printed on stdout: {}",
            self.so()
        );
        assert!(
            self.stderr.is_empty(),
            "{ctx}: printed on stderr: {}",
            self.se()
        );
    }
}

/// A spawned child. Dropping it unfinished (e.g. while a failed assertion
/// unwinds) kills and reaps it, so no process outlives its test's temp dir.
struct Running {
    child: Child,
    start: Instant,
    what: String,
    writer: Option<JoinHandle<()>>,
    out: Option<JoinHandle<Vec<u8>>>,
    err: Option<JoinHandle<Vec<u8>>>,
}

fn spawn(mut cmd: Command, input: Option<Vec<u8>>) -> Running {
    let what: String = format!("{cmd:?}").chars().take(400).collect();
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    if input.is_some() {
        cmd.stdin(Stdio::piped());
    }
    let start = Instant::now();
    let mut child = cmd
        .spawn()
        .unwrap_or_else(|e| panic!("spawning {what}: {e}"));
    let writer = input.map(|bytes| {
        let mut stdin = child.stdin.take().unwrap();
        // A child that stops reading (size cap, early exit) closes the pipe:
        // the write error is expected and ignored.
        std::thread::spawn(move || {
            let _ = stdin.write_all(&bytes);
        })
    });
    let mut so = child.stdout.take().unwrap();
    let mut se = child.stderr.take().unwrap();
    let out = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = so.read_to_end(&mut b);
        b
    });
    let err = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = se.read_to_end(&mut b);
        b
    });
    Running {
        child,
        start,
        what,
        writer,
        out: Some(out),
        err: Some(err),
    }
}

impl Running {
    fn exited(&mut self) -> bool {
        self.child.try_wait().unwrap().is_some()
    }

    fn finish(mut self, timeout: Duration) -> Out {
        let status = loop {
            if let Some(s) = self.child.try_wait().unwrap() {
                break s;
            }
            if self.start.elapsed() > timeout {
                let _ = self.child.kill();
                let _ = self.child.wait();
                panic!("{} did not finish within {timeout:?}", self.what);
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        let elapsed = self.start.elapsed();
        if let Some(w) = self.writer.take() {
            let _ = w.join();
        }
        Out {
            status,
            stdout: self.out.take().unwrap().join().unwrap(),
            stderr: self.err.take().unwrap().join().unwrap(),
            elapsed,
            what: std::mem::take(&mut self.what),
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn run(cmd: Command, input: Option<Vec<u8>>) -> Out {
    spawn(cmd, input).finish(CMD_TIMEOUT)
}

/// A private agent-swarm installation: config, data, cache, home and work
/// dirs, fake tmux, guard claude, private socket name.
struct Env {
    root: tempfile::TempDir,
    socket: String,
    work: PathBuf,
}

impl Env {
    /// No config file, no data/config/cache dirs yet.
    fn bare() -> Env {
        let root = tempfile::Builder::new()
            .prefix("xdb-test-")
            .tempdir()
            .unwrap();
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let socket = format!("xdb-test-{}-{n}", std::process::id());
        for d in ["home", "work", "bin"] {
            std::fs::create_dir_all(root.path().join(d)).unwrap();
        }
        write_exec(&root.path().join("bin/tmux"), FAKE_TMUX);
        write_exec(&root.path().join("bin/claude"), GUARD_CLAUDE);
        let work = root.path().join("work").canonicalize().unwrap();
        Env { root, socket, work }
    }

    fn new() -> Env {
        Env::with_config("")
    }

    /// `extra` goes between the top-level keys and the generated tables.
    fn with_config(extra: &str) -> Env {
        let env = Env::bare();
        env.write_config(&format!(
            "default_tool = \"shell\"\n{extra}\n{}",
            env.base_tables()
        ));
        env
    }

    fn base_tables(&self) -> String {
        format!(
            "[tmux]\nsocket_name = \"{}\"\nbinary = \"{}\"\nload_user_config = false\n\
             command_timeout_ms = 10000\n[tools.shell]\ncommand = \"/bin/sh\"\n\
             [tools.claude]\ncommand = \"{}\"\n",
            self.socket,
            self.fake_tmux().display(),
            self.path("bin/claude").display()
        )
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.root.path().join(rel)
    }
    fn fake_tmux(&self) -> PathBuf {
        self.path("bin/tmux")
    }
    fn config_dir(&self) -> PathBuf {
        self.path("config")
    }
    fn config_file(&self) -> PathBuf {
        self.config_dir().join("config.toml")
    }
    fn data_dir(&self) -> PathBuf {
        self.path("data")
    }
    fn cache_dir(&self) -> PathBuf {
        self.path("cache")
    }
    fn home(&self) -> PathBuf {
        self.path("home")
    }
    fn db_path(&self) -> PathBuf {
        self.data_dir().join("agent-swarm.db")
    }
    fn tmux_log(&self) -> PathBuf {
        self.path("tmux-calls.log")
    }

    fn write_config(&self, text: &str) {
        std::fs::create_dir_all(self.config_dir()).unwrap();
        std::fs::write(self.config_file(), text).unwrap();
    }

    /// A directory under the work dir.
    fn dir(&self, name: &str) -> PathBuf {
        let p = self.work.join(name);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn cmd_program(&self, program: &str) -> Command {
        let mut c = Command::new(program);
        let path = format!(
            "{}:{}",
            self.path("bin").display(),
            std::env::var("PATH").unwrap_or_default()
        );
        c.env("AGENT_SWARM_CONFIG_DIR", self.config_dir())
            .env("AGENT_SWARM_DATA_DIR", self.data_dir())
            .env("AGENT_SWARM_CACHE_DIR", self.cache_dir())
            .env("AGENT_SWARM_SOCKET", &self.socket)
            .env("HOME", self.home())
            .env("PATH", path)
            .env("NO_COLOR", "1")
            .env("SHELL", "/bin/sh")
            .env("XDB_TMUX_LOG", self.tmux_log())
            .env_remove("AGENT_SWARM_SESSION_ID")
            .env_remove("AGENT_SWARM_BIN")
            .env_remove("AGENT_SWARM_LOG")
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_CACHE_HOME")
            .env_remove("XDG_RUNTIME_DIR")
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .current_dir(self.root.path())
            .stdin(Stdio::null());
        c
    }

    fn cmd(&self) -> Command {
        self.cmd_program(BIN)
    }

    fn out(&self, args: &[&str]) -> Out {
        let mut c = self.cmd();
        c.args(args);
        run(c, None)
    }

    fn ok(&self, args: &[&str]) -> String {
        let o = self.out(args);
        assert!(
            o.status.success(),
            "agent-swarm {args:?} failed ({}):\nstdout: {}\nstderr: {}",
            o.status,
            o.so(),
            o.se()
        );
        o.so()
    }

    /// Run and require a clean failure (exit 1, never a panic or a signal);
    /// returns stderr.
    fn fail(&self, args: &[&str]) -> String {
        let o = self.out(args);
        assert_eq!(
            o.code(),
            Some(1),
            "agent-swarm {args:?} must fail with exit 1:\nstdout: {}\nstderr: {}",
            o.so(),
            o.se()
        );
        assert!(!o.se().contains("panicked"), "{}", o.se());
        o.se()
    }

    fn json(&self, args: &[&str]) -> Value {
        let mut a = vec!["--json"];
        a.extend_from_slice(args);
        let out = self.ok(&a);
        serde_json::from_str(&out).unwrap_or_else(|e| panic!("bad json from {args:?}: {e}\n{out}"))
    }

    /// `add <work dir> -t <title> [extra]`; returns the id.
    fn add(&self, title: &str, extra: &[&str]) -> String {
        let work = self.work.to_string_lossy().into_owned();
        let mut a = vec!["add", work.as_str(), "-t", title];
        a.extend_from_slice(extra);
        self.json(&a)["id"].as_str().unwrap().to_string()
    }

    fn show(&self, target: &str) -> Value {
        self.json(&["session", "show", target])
    }

    fn db(&self) -> Db {
        Db::open(&self.db_path()).unwrap()
    }

    fn hook_cmd(&self, event: &str, session: &str, extra: &[&str]) -> Command {
        let mut c = self.cmd();
        c.args(["hook", event, "--session", session, "--data-dir"])
            .arg(self.data_dir())
            .args(extra);
        c
    }

    fn hook(&self, event: &str, session: &str, payload: &[u8]) -> Out {
        run(self.hook_cmd(event, session, &[]), Some(payload.to_vec()))
    }

    fn hook_json(&self, event: &str, session: &str, payload: &Value) -> Out {
        self.hook(event, session, payload.to_string().as_bytes())
    }

    fn import_out(&self, from: &Path, extra: &[&str]) -> Out {
        let mut c = self.cmd();
        c.args(["--json", "import", "agent-deck", "--from"])
            .arg(from)
            .arg("--deck-config")
            .arg(self.path("no-such-deck-config.toml"))
            .args(extra);
        run(c, None)
    }

    fn import_json(&self, from: &Path, extra: &[&str]) -> Value {
        let o = self.import_out(from, extra);
        assert!(
            o.status.success(),
            "import {extra:?} failed: {}\n{}",
            o.se(),
            o.so()
        );
        serde_json::from_slice(&o.stdout).unwrap()
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        // tmux is faked, so no server should exist; if one ever did, it is
        // on this private socket only.
        let _ = Command::new("tmux")
            .args(["-L", &self.socket, "kill-server"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let uid = std::fs::metadata("/proc/self")
            .map(|m| m.uid())
            .unwrap_or(0);
        let base = std::env::var_os("TMUX_TMPDIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        let _ = std::fs::remove_file(base.join(format!("tmux-{uid}")).join(&self.socket));
    }
}

/// Every file below `dir` (relative path → bytes; `None` for directories).
/// `-shm` files are skipped when `skip_shm` (readers legitimately use them).
fn snapshot(dir: &Path, skip_shm: bool) -> BTreeMap<String, Option<Vec<u8>>> {
    fn walk(base: &Path, dir: &Path, skip_shm: bool, out: &mut BTreeMap<String, Option<Vec<u8>>>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for e in rd.flatten() {
            let p = e.path();
            let rel = p.strip_prefix(base).unwrap().to_string_lossy().into_owned();
            if skip_shm && rel.ends_with("-shm") {
                continue;
            }
            if p.is_dir() {
                out.insert(rel, None);
                walk(base, &p, skip_shm, out);
            } else {
                out.insert(rel, Some(std::fs::read(&p).unwrap_or_default()));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, skip_shm, &mut out);
    out
}

/// Schema and every row of a database, read through a read-only connection.
fn dump(path: &Path) -> Vec<String> {
    let c = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let mut out = Vec::new();
    let v: i64 = c
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    out.push(format!("user_version={v}"));
    let schema: Vec<(String, String, Option<String>)> = {
        let mut st = c
            .prepare("SELECT type, name, sql FROM sqlite_master ORDER BY type, name")
            .unwrap();
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    };
    for (ty, name, sql) in &schema {
        out.push(format!("{ty} {name}: {sql:?}"));
    }
    for (ty, name, _) in &schema {
        if ty != "table" {
            continue;
        }
        let mut st = c
            .prepare(&format!("SELECT * FROM \"{name}\" ORDER BY rowid"))
            .unwrap();
        let n = st.column_count();
        let rows = st
            .query_map([], |r| {
                let mut v = Vec::with_capacity(n);
                for i in 0..n {
                    v.push(format!("{:?}", r.get::<_, Sql>(i)?));
                }
                Ok(v.join("|"))
            })
            .unwrap();
        for row in rows {
            out.push(format!("{name}: {}", row.unwrap()));
        }
    }
    out
}

fn now_ms() -> i64 {
    agent_swarm::core::util::now_ms()
}

/// A session row as `add` would create it (for lib-level tests).
fn sample(id: &str, title: &str) -> Session {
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

fn metric_count(db: &Db, name: &str) -> i64 {
    db.list_metrics()
        .unwrap()
        .into_iter()
        .find(|m| m.name == name)
        .map_or(0, |m| m.count)
}

fn rev(db: &Db, id: &str) -> i64 {
    db.get_session(id).unwrap().unwrap().status_rev
}

fn exit_death(db: &Db, id: &str, launch_gen: i64, expected_rev: Option<i64>) -> bool {
    let v = death::classify(
        &PaneEnd::Exited {
            status: Some(1),
            signal: None,
            dead_time_s: None,
        },
        &LaunchFacts::default(),
        None,
        now_ms(),
    );
    db.record_death(
        &NewDeath {
            session_id: id,
            launch_gen,
            verdict: &v,
            started_at: None,
            detected_at: now_ms(),
            tail: Some("last words"),
            unit: None,
            server_unit: None,
            set_status: true,
        },
        expected_rev,
    )
    .unwrap()
}

// ----- schema fixtures (copied from what each release shipped) ------------

/// Schema v1, as `MIGRATIONS[0]` in src/core/db.rs.
const V1_SQL: &str = r#"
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
"#;

/// The v1 → v2 delta, as `MIGRATIONS[1]`.
const V2_DELTA_SQL: &str = r#"
UPDATE sessions SET title = title || ' [' || id || ']'
 WHERE rowid NOT IN (SELECT MIN(rowid) FROM sessions GROUP BY title);
CREATE UNIQUE INDEX sessions_title ON sessions(title);
ALTER TABLE sessions ADD COLUMN imported_from TEXT;
CREATE UNIQUE INDEX sessions_imported_from ON sessions(imported_from)
    WHERE imported_from IS NOT NULL;
ALTER TABLE inbox ADD COLUMN notice TEXT;
ALTER TABLE inbox ADD COLUMN woke_at INTEGER;
"#;

/// A v1 row (only v1 columns).
struct V1Row<'a> {
    id: &'a str,
    title: &'a str,
    status: &'a str,
    source: &'a str,
    launch_gen: i64,
    archived: Option<i64>,
    parent: Option<&'a str>,
    group: Option<&'a str>,
}

fn v1_row<'a>(id: &'a str, title: &'a str, status: &'a str, launch_gen: i64) -> V1Row<'a> {
    V1Row {
        id,
        title,
        status,
        source: "hook",
        launch_gen,
        archived: None,
        parent: None,
        group: None,
    }
}

fn v1_insert(c: &Connection, r: &V1Row<'_>) {
    c.execute(
        "INSERT INTO sessions (id, title, path, group_name, tool, account, status, status_source, \
         status_detail, status_updated_at, status_rev, tmux_session, tool_session_id, tool_resumable, \
         parent_id, created_at, last_activity_at, archived_at, launch_gen) \
         VALUES (?1, ?2, '/tmp', ?3, 'claude', NULL, ?4, ?5, 'd-' || ?1, 7, 11, 'as-' || ?1, \
         'conv-' || ?1, 1, ?6, 3, 9, ?7, ?8)",
        params![
            r.id, r.title, r.group, r.status, r.source, r.parent, r.archived, r.launch_gen
        ],
    )
    .unwrap();
}

fn v1_store(path: &Path) -> Connection {
    let c = Connection::open(path).unwrap();
    c.execute_batch(V1_SQL).unwrap();
    c.pragma_update(None, "user_version", 1).unwrap();
    c
}

fn v2_store(path: &Path) -> Connection {
    let c = v1_store(path);
    c.execute_batch(V2_DELTA_SQL).unwrap();
    c.pragma_update(None, "user_version", 2).unwrap();
    c
}

/// The v1 columns of every session, keyed by id, title excluded.
fn v1_columns_without_title(path: &Path) -> BTreeMap<String, String> {
    let c = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let mut st = c
        .prepare(
            "SELECT id, path, group_name, tool, account, status, status_source, status_detail, \
             status_updated_at, status_rev, tmux_session, tool_session_id, tool_resumable, parent_id, \
             created_at, last_activity_at, archived_at, launch_gen FROM sessions",
        )
        .unwrap();
    st.query_map([], |r| {
        let mut v = Vec::new();
        for i in 1..18 {
            v.push(format!("{:?}", r.get::<_, Sql>(i)?));
        }
        Ok((r.get::<_, String>(0)?, v.join("|")))
    })
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

// ===========================================================================
// Schema migrations
// ===========================================================================

#[test]
fn v1_store_with_duplicate_titles_migrates_through_v2_to_v3_keeping_every_row() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("v1.db");
    {
        let c = v1_store(&p);
        c.execute_batch(
            "INSERT INTO groups VALUES ('work', 1, 1, 5), ('play', 2, 0, 6);
             INSERT INTO metrics VALUES ('hook.total', 3, 30, 20, 5, 9.5, 77);
             INSERT INTO meta VALUES ('last_gc_at', '42');",
        )
        .unwrap();
        // rowid order matters: the first "dup" keeps its title
        let rows = [
            V1Row {
                group: Some("work"),
                ..v1_row("d1", "dup", "running", 3)
            },
            V1Row {
                source: "tmux",
                parent: Some("d1"),
                group: Some("work"),
                ..v1_row("d2", "dup", "idle", 1)
            },
            V1Row {
                source: "user",
                parent: Some("d1"),
                ..v1_row("d3", "dup", "stopped", 2)
            },
            V1Row {
                source: "user",
                group: Some("play"),
                ..v1_row("s1", "starting", "starting", 1)
            },
            v1_row("w1", "waiting", "waiting", 5),
            V1Row {
                source: "tmux",
                ..v1_row("e1", "errored", "error", 2)
            },
            V1Row {
                archived: Some(99),
                ..v1_row("a1", "archived-live", "running", 4)
            },
            V1Row {
                source: "system",
                ..v1_row("z0", "never-started", "stopped", 0)
            },
            // a live status without any launch (hooks only)
            v1_row("h0", "hook-only", "running", 0),
        ];
        for r in &rows {
            v1_insert(&c, r);
        }
        c.execute_batch(
            "INSERT INTO inbox (session_id, from_session_id, kind, body, created_at)
                 VALUES ('d1', 'd2', 'done', 'child finished', 10), ('d1', NULL, 'note', 'n', 11);
             INSERT INTO events (session_id, kind, detail, created_at)
                 VALUES ('d1', 'created', 'dup', 1), (NULL, 'gc', NULL, 2);",
        )
        .unwrap();
    }
    let before = v1_columns_without_title(&p);

    let db = Db::open(&p).unwrap();
    assert_eq!(db.schema(), SCHEMA_VERSION);
    assert_eq!(db.schema_version().unwrap(), SCHEMA_VERSION);
    assert!(db.has_deaths());
    assert!(db.has_column("sessions", "imported_from").unwrap());
    assert!(db.has_column("inbox", "notice").unwrap());
    assert!(db.has_column("inbox", "woke_at").unwrap());
    // no v1 value changed besides the de-duplicated titles
    assert_eq!(v1_columns_without_title(&p), before);
    let title = |id: &str| db.get_session(id).unwrap().unwrap().title;
    assert_eq!(title("d1"), "dup");
    assert_eq!(title("d2"), "dup [d2]");
    assert_eq!(title("d3"), "dup [d3]");
    assert_eq!(title("w1"), "waiting");

    // v3: live, unarchived rows are meant to run and their launch is open;
    // everything else is closed and not meant to run.
    for id in ["d1", "d2", "s1", "w1", "h0"] {
        let s = db.get_session(id).unwrap().unwrap();
        assert!(s.desired_running, "{id}");
        assert!(s.launch_open(), "{id}");
    }
    for id in ["d3", "e1", "a1", "z0"] {
        let s = db.get_session(id).unwrap().unwrap();
        assert!(!s.desired_running, "{id}");
        assert!(!s.launch_open(), "{id}");
        assert_eq!(s.ended_gen, s.launch_gen, "{id}");
    }
    let d1 = db.get_session("d1").unwrap().unwrap();
    assert_eq!(d1.ended_gen, 2);
    assert_eq!(d1.started_at, None);
    assert_eq!(d1.launch_boot_id, None);
    for id in ["d1", "d2", "z0"] {
        assert_eq!(db.imported_from(id).unwrap(), None);
    }
    // inbox, events, metrics, meta, groups survive
    let inbox = db.peek_inbox("d1").unwrap();
    assert_eq!(inbox.len(), 2);
    let (notice, woke): (Option<String>, Option<i64>) = db
        .conn()
        .query_row(
            "SELECT notice, woke_at FROM inbox WHERE body = 'child finished'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((notice, woke), (None, None));
    assert_eq!(db.count_events("d1", "created").unwrap(), 1);
    assert_eq!(metric_count(&db, "hook.total"), 3);
    assert_eq!(db.get_meta("last_gc_at").unwrap().as_deref(), Some("42"));
    let groups = db.list_groups().unwrap();
    assert_eq!(groups.len(), 2);
    assert!(groups.iter().any(|g| g.name == "work" && g.collapsed));
    assert!(db.last_deaths().unwrap().is_empty());

    // the constraints of the new schema hold: titles are unique within a
    // group (d1 "dup" and d2 "dup [d2]" are in work, d3 is ungrouped)
    let mut x1 = sample("x1", "dup");
    x1.group = Some("work".into());
    let err = db.insert_session(&x1).unwrap_err();
    assert!(
        err.to_string()
            .contains("a session titled 'dup' already exists in group 'work'"),
        "{err}"
    );
    let err = db.rename_session("d2", "dup").unwrap_err();
    assert!(err.to_string().contains("already exists"), "{err}");
    // ... and the same title in another group is fine (v5)
    assert!(db.rename_session("d3", "dup [d2]").unwrap());
    assert!(db.insert_session(&sample("x0", "dup")).is_ok());
    assert_eq!(db.get_session("x0").unwrap().unwrap().group, None);
    let fk: Vec<String> = db
        .conn()
        .prepare("PRAGMA foreign_key_check")
        .unwrap()
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert!(fk.is_empty(), "{fk:?}");
    assert_eq!(db.quick_check().unwrap(), "ok");
    // foreign keys are enforced after the migration
    let mut orphan = sample("x2", "orphan");
    orphan.parent_id = Some("no-such-parent".into());
    assert!(db.insert_session(&orphan).is_err());
    // cascades of the v1 schema still work
    assert!(db.delete_session("d1", 5).unwrap());
    assert_eq!(db.get_session("d2").unwrap().unwrap().parent_id, None);
    assert!(db.peek_inbox("d1").unwrap().is_empty());
}

#[test]
fn v1_store_is_read_as_is_by_doctor_and_dry_run_import_and_upgraded_by_list() {
    let env = Env::new();
    std::fs::create_dir_all(env.data_dir()).unwrap();
    {
        let c = v1_store(&env.db_path());
        v1_insert(
            &c,
            &v1_row("11111111-0000-4000-8000-000000000001", "dup", "stopped", 0),
        );
        v1_insert(
            &c,
            &v1_row("22222222-0000-4000-8000-000000000002", "dup", "stopped", 0),
        );
    }
    let version = || -> i64 {
        Connection::open_with_flags(env.db_path(), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap()
    };
    let d = env.json(&["doctor"]);
    let db_check = d["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "database")
        .unwrap()
        .clone();
    assert!(
        db_check["message"].as_str().unwrap().contains("schema v1"),
        "{db_check:#}"
    );
    assert_eq!(version(), 1, "doctor must not migrate");

    // a dry-run import reads the v1 store (no imported_from column) as is
    let deck = env.path("deck/state.db");
    {
        let c = deck_db(&deck, "delete", DECK_SCHEMA);
        // ungrouped, like the v1 rows: the title is taken in its group
        deck_instance(
            &c,
            "aaaa0001",
            "dup",
            &env.dir("p"),
            &[("group_path", tv(""))],
        );
    }
    let r = env.import_json(&deck, &["--dry-run"]);
    assert_eq!(r["summary"]["imported"], 1);
    assert_eq!(entry(&r, "aaaa0001")["title"], "dup-aaaa");
    assert_eq!(version(), 1, "a dry run must not migrate");

    // any writing command migrates; the duplicate gets its id appended
    let list = env.json(&["list", "--no-refresh"]);
    assert_eq!(version(), SCHEMA_VERSION);
    let mut titles: Vec<String> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["title"].as_str().unwrap().to_string())
        .collect();
    titles.sort();
    assert_eq!(
        titles,
        vec!["dup", "dup [22222222-0000-4000-8000-000000000002]"]
    );
    // and the titles are now resolvable handles
    assert_eq!(
        env.show("dup")["id"],
        "11111111-0000-4000-8000-000000000001"
    );
}

#[test]
fn every_schema_version_reopens_idempotently() {
    let dir = tempfile::tempdir().unwrap();
    for version in 0..=3 {
        let p = dir.path().join(format!("v{version}.db"));
        match version {
            0 => {}
            1 => {
                let c = v1_store(&p);
                v1_insert(&c, &v1_row("a", "same", "idle", 2));
                v1_insert(&c, &v1_row("b", "same", "stopped", 1));
            }
            2 => {
                let c = v2_store(&p);
                v1_insert(&c, &v1_row("a", "one", "waiting", 2));
                c.execute(
                    "UPDATE sessions SET imported_from = 'agent-deck:x' WHERE id = 'a'",
                    [],
                )
                .unwrap();
            }
            _ => {
                let db = Db::open(&p).unwrap();
                db.insert_session(&sample("a", "one")).unwrap();
                db.push_inbox("a", None, "k", "b", 1).unwrap();
            }
        }
        drop(Db::open(&p).unwrap());
        let first = dump(&p);
        for _ in 0..3 {
            let db = Db::open(&p).unwrap();
            assert_eq!(db.schema_version().unwrap(), SCHEMA_VERSION, "v{version}");
            let mode: String = db
                .conn()
                .query_row("PRAGMA journal_mode", [], |r| r.get(0))
                .unwrap();
            assert_eq!(mode, "wal", "v{version}");
        }
        assert_eq!(dump(&p), first, "re-opening a v{version} store changed it");
        // titles are unique per group (v5): one index, the global one gone
        let indexes = first
            .iter()
            .filter(|l| l.starts_with("index sessions_group_title:"))
            .count();
        assert_eq!(indexes, 1, "v{version}: {first:#?}");
        assert!(
            !first.iter().any(|l| l.starts_with("index sessions_title:")),
            "v{version}: {first:#?}"
        );
        assert!(
            first.iter().any(|l| l.starts_with("table session_deaths:")),
            "v{version}"
        );
    }
}

#[test]
fn a_failing_migration_rolls_back_completely() {
    // A v1 store whose de-duplicated title collides with an existing one:
    // the unique index cannot be built. Whatever the cause, a failed
    // migration must leave the v1 store exactly as it was.
    let env = Env::new();
    std::fs::create_dir_all(env.data_dir()).unwrap();
    {
        let c = v1_store(&env.db_path());
        v1_insert(&c, &v1_row("k1", "x", "stopped", 0));
        v1_insert(&c, &v1_row("k2", "x", "stopped", 0));
        v1_insert(&c, &v1_row("k3", "x [k2]", "stopped", 0));
    }
    let before = dump(&env.db_path());
    match Db::open(&env.db_path()) {
        Err(e) => assert!(e.to_string().contains("UNIQUE"), "{e}"),
        Ok(_) => panic!("migration unexpectedly succeeded"),
    }
    assert_eq!(
        dump(&env.db_path()),
        before,
        "partial migration left behind"
    );
    let err = env.fail(&["list", "--no-refresh"]);
    assert!(err.contains("sessions.title"), "{err}");
    assert_eq!(dump(&env.db_path()), before);
}

#[test]
fn a_newer_schema_is_refused_everywhere_and_left_untouched() {
    let env = Env::new();
    let id = env.add("keep", &[]);
    {
        let c = Connection::open(env.db_path()).unwrap();
        c.execute_batch(
            "ALTER TABLE sessions ADD COLUMN future TEXT; CREATE TABLE future_things(x);",
        )
        .unwrap();
        c.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
    }
    let before = store_files(&env.data_dir());
    let db_path = env.db_path().display().to_string();

    match Db::open(&env.db_path()) {
        Err(Error::SchemaTooNew {
            found, supported, ..
        }) => assert_eq!((found, supported), (SCHEMA_VERSION + 1, SCHEMA_VERSION)),
        other => panic!("expected SchemaTooNew, got {other:?}"),
    }
    assert!(matches!(
        Db::open_read_only(&env.db_path()),
        Err(Error::SchemaTooNew { .. })
    ));
    let work = env.work.to_string_lossy().into_owned();
    let deck = env.path("deck/state.db");
    {
        let c = deck_db(&deck, "delete", DECK_SCHEMA);
        deck_instance(&c, "n1", "new", &env.dir("n"), &[]);
    }
    let deck_s = deck.to_string_lossy().into_owned();
    for args in [
        vec!["list", "--no-refresh"],
        vec!["status"],
        vec!["add", work.as_str(), "-t", "x"],
        vec!["rename", "keep", "y"],
        vec!["inbox", "peek", "keep"],
        vec!["gc"],
        vec![
            "import",
            "agent-deck",
            "--from",
            deck_s.as_str(),
            "--dry-run",
        ],
        vec!["import", "agent-deck", "--from", deck_s.as_str()],
    ] {
        let err = env.fail(&args);
        assert!(
            err.contains(&format!("schema version {}", SCHEMA_VERSION + 1))
                && err.contains("upgrade agent-swarm")
                && err.contains(&db_path),
            "{args:?}: {err}"
        );
    }
    let d = env.out(&["--json", "doctor"]);
    assert_eq!(d.code(), Some(1));
    let v: Value = serde_json::from_slice(&d.stdout).unwrap();
    assert_eq!(v["ok"], false);
    // the hook stays silent and changes nothing
    env.hook_json("Stop", &id, &json!({"last_assistant_message": "NEED: x"}))
        .assert_silent_success("hook on a newer schema");
    assert_eq!(store_files(&env.data_dir()), before);
}

#[test]
fn read_only_open_never_creates_migrates_or_writes() {
    let dir = tempfile::tempdir().unwrap();
    // missing: no file, not even its directory
    let missing = dir.path().join("sub/deeper/x.db");
    assert!(Db::open_read_only(&missing).is_err());
    assert!(!dir.path().join("sub").exists());

    // a v1 store in rollback-journal mode: read with computed v3 values
    let p = dir.path().join("v1/agent-swarm.db");
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    {
        let c = v1_store(&p);
        v1_insert(&c, &v1_row("l1", "live", "running", 2));
        v1_insert(&c, &v1_row("s1", "stopped", "stopped", 1));
        c.execute("INSERT INTO meta VALUES ('k', 'v')", []).unwrap();
    }
    let before = snapshot(p.parent().unwrap(), false);
    {
        let ro = Db::open_read_only(&p).unwrap();
        assert_eq!(ro.schema(), 1);
        assert!(!ro.has_deaths());
        let all = ro.list_sessions(true).unwrap();
        assert_eq!(all.len(), 2);
        let l1 = ro.get_session("l1").unwrap().unwrap();
        assert!(l1.desired_running && l1.launch_open());
        assert_eq!(l1.ended_gen, 1);
        let s1 = ro.get_session("s1").unwrap().unwrap();
        assert!(!s1.desired_running && !s1.launch_open());
        assert_eq!(ro.imported_from("l1").unwrap(), None);
        assert!(ro.deaths_for("l1", 5).unwrap().is_empty());
        assert!(ro.last_deaths().unwrap().is_empty());
        assert_eq!(ro.get_meta("k").unwrap().as_deref(), Some("v"));
        assert!(ro.peek_inbox("l1").unwrap().is_empty());
        // every write is refused
        assert!(ro.set_meta("k", "w").is_err());
        assert!(
            ro.set_status("l1", Status::Idle, StatusSource::User, None, 2)
                .is_err()
        );
        assert!(ro.insert_session(&sample("n", "new")).is_err());
        assert!(ro.conn().execute_batch("CREATE TABLE t(x)").is_err());
        assert!(ro.conn().execute_batch("PRAGMA user_version = 9").is_err());
    }
    assert_eq!(
        snapshot(p.parent().unwrap(), false),
        before,
        "a read-only open changed or created files"
    );

    // a v3 store in WAL mode: same, the main file is untouched
    let p3 = dir.path().join("v3/agent-swarm.db");
    {
        let db = Db::open(&p3).unwrap();
        db.insert_session(&sample("r1", "one")).unwrap();
    }
    let main_before = std::fs::read(&p3).unwrap();
    {
        let ro = Db::open_read_only(&p3).unwrap();
        assert_eq!(ro.schema(), SCHEMA_VERSION);
        assert_eq!(ro.list_sessions(true).unwrap().len(), 1);
        assert!(ro.delete_session("r1", 1).is_err());
    }
    assert_eq!(std::fs::read(&p3).unwrap(), main_before);
    assert!(Db::open(&p3).unwrap().get_session("r1").unwrap().is_some());
}

/// The kinds of broken store a user can end up with.
const BROKEN_KINDS: [&str; 3] = ["text file", "corrupt pages", "directory"];

fn make_broken_store(env: &Env, kind: &str) {
    let p = env.db_path();
    match kind {
        "text file" => {
            std::fs::create_dir_all(env.data_dir()).unwrap();
            std::fs::write(&p, "precious notes, not a database\n").unwrap();
        }
        "corrupt pages" => {
            let db = Db::open(&p).unwrap();
            for i in 0..40 {
                db.insert_session(&sample(&format!("c{i}"), &format!("c{i}")))
                    .unwrap();
            }
            drop(db);
            let mut b = std::fs::read(&p).unwrap();
            assert!(b.len() > 8192);
            for x in b.iter_mut().skip(4096) {
                *x = 0x5a;
            }
            std::fs::write(&p, b).unwrap();
        }
        _ => {
            std::fs::create_dir_all(&p).unwrap();
            std::fs::write(p.join("marker"), "keep me").unwrap();
        }
    }
}

/// The files of a data dir, ignoring `-shm` files, empty `-wal` files (a
/// reader may leave those behind; they hold no data) and the empty
/// `runtime` dir every command creates.
fn store_files(dir: &Path) -> BTreeMap<String, Option<Vec<u8>>> {
    snapshot(dir, true)
        .into_iter()
        .filter(|(k, v)| !(k.ends_with("-wal") && v.as_ref().is_some_and(Vec::is_empty)))
        .filter(|(k, _)| k != "runtime")
        .collect()
}

#[test]
fn broken_store_files_fail_cleanly_and_are_never_clobbered() {
    for kind in BROKEN_KINDS {
        let env = Env::new();
        make_broken_store(&env, kind);
        let before = store_files(&env.data_dir());
        let work = env.work.to_string_lossy().into_owned();
        for args in [
            vec!["list", "--no-refresh"],
            vec!["status", "--no-refresh"],
            vec!["add", work.as_str(), "-t", "new"],
            vec!["session", "show", "c1"],
        ] {
            let err = env.fail(&args);
            assert!(err.starts_with("agent-swarm: "), "{kind} {args:?}: {err}");
        }
        let d = env.out(&["--json", "doctor"]);
        assert_eq!(d.code(), Some(1), "{kind}: {}", d.se());
        let v: Value = serde_json::from_slice(&d.stdout).unwrap();
        assert_eq!(v["ok"], false, "{kind}");
        env.hook_json("Stop", "c1", &json!({}))
            .assert_silent_success(kind);
        assert_eq!(
            store_files(&env.data_dir()),
            before,
            "{kind}: the broken store was modified"
        );
    }
}

#[test]
fn database_errors_name_the_file_once() {
    for kind in ["text file", "corrupt pages"] {
        let env = Env::new();
        make_broken_store(&env, kind);
        let err = env.fail(&["list", "--no-refresh"]);
        assert!(
            err.contains(&env.db_path().display().to_string()),
            "{kind}: the error does not say which file: {err}"
        );
        for phrase in ["file is not a database", "database disk image is malformed"] {
            assert!(
                err.matches(phrase).count() <= 1,
                "{kind}: message repeats itself: {err}"
            );
        }
    }
}

#[test]
fn a_zero_byte_store_file_is_initialised_in_place_by_writing_commands() {
    let env = Env::new();
    std::fs::create_dir_all(env.data_dir()).unwrap();
    std::fs::write(env.db_path(), b"").unwrap();
    assert_eq!(env.json(&["list", "--no-refresh"]), json!([]));
    assert_eq!(env.db().schema_version().unwrap(), SCHEMA_VERSION);
    env.add("after-empty", &[]);
}

#[test]
fn read_only_commands_accept_a_zero_byte_store_file() {
    let env = Env::new();
    std::fs::create_dir_all(env.data_dir()).unwrap();
    std::fs::write(env.db_path(), b"").unwrap();
    let d = env.out(&["--json", "doctor"]);
    let v: Value = serde_json::from_slice(&d.stdout).unwrap();
    assert_eq!(v["ok"], true, "{v:#}");
    let deck = env.path("deck/state.db");
    {
        let c = deck_db(&deck, "delete", DECK_SCHEMA);
        deck_instance(&c, "z1", "z", &env.dir("z"), &[]);
    }
    let o = env.import_out(&deck, &["--dry-run"]);
    assert!(o.status.success(), "{}", o.se());
    assert_eq!(std::fs::metadata(env.db_path()).unwrap().len(), 0);
}

#[test]
fn the_store_is_not_world_readable() {
    let env = Env::new();
    let mut c = env.cmd_program("/bin/sh");
    c.args(["-c", "umask 022; exec \"$0\" \"$@\"", BIN, "add"])
        .arg(&env.work)
        .args(["-t", "perm"]);
    assert!(run(c, None).status.success());
    assert_eq!(
        mode(&env.db_path()) & 0o077,
        0,
        "{:o}",
        mode(&env.db_path())
    );
}

#[test]
fn a_non_utf8_data_dir_is_used_verbatim_or_refused() {
    let env = Env::new();
    let mut raw = env.root.path().as_os_str().to_os_string().into_vec();
    raw.extend_from_slice(b"/data-\xff");
    let data = PathBuf::from(OsString::from_vec(raw));
    let mut c = env.cmd();
    c.env("AGENT_SWARM_DATA_DIR", &data)
        .args(["add"])
        .arg(&env.work)
        .args(["-t", "bytes"]);
    let o = run(c, None);
    let lossy = env.path("data-\u{fffd}");
    assert!(
        !lossy.exists(),
        "agent-swarm wrote to {} instead of the requested directory",
        lossy.display()
    );
    assert!(
        !o.status.success() || data.join("agent-swarm.db").exists(),
        "{}",
        o.se()
    );
}

// ===========================================================================
// Concurrency, compare-and-set, cascades, bounded tables, unique titles
// ===========================================================================

#[test]
fn hooks_adds_and_status_passes_from_many_processes_lose_nothing() {
    let env = Env::new();
    let work = env.work.to_string_lossy().into_owned();
    let boss = env.add("boss", &[]);
    let kid = env.add("kid", &["-c", "claude", "--parent", "boss"]);
    // status passes skip archived rows, so every hook below must land
    env.ok(&["session", "archive", "kid"]);
    let hooks_before = metric_count(&env.db(), "hook.total");

    const HOOKS: usize = 60;
    let mut running: Vec<(&str, Running)> = Vec::new();
    for i in 0..HOOKS {
        let (ev, payload) = match i % 3 {
            0 => (
                "Stop",
                json!({"session_id": "conv-kid", "last_assistant_message": format!("step {i}\nNEED: input {i}")}),
            ),
            1 => (
                "PreToolUse",
                json!({"session_id": "conv-kid", "tool_name": "Bash"}),
            ),
            _ => (
                "Notification",
                json!({"notification_type": "permission_prompt"}),
            ),
        };
        running.push((
            "hook",
            spawn(
                env.hook_cmd(ev, &kid, &[]),
                Some(payload.to_string().into_bytes()),
            ),
        ));
        if i % 6 == 0 {
            let mut c = env.cmd();
            c.args(["add", &work, "-t", &format!("c-{i}")]);
            running.push(("add", spawn(c, None)));
            let mut c = env.cmd();
            c.args(["add", &work]);
            running.push(("add", spawn(c, None)));
        }
        if i % 8 == 0 {
            let mut c = env.cmd();
            c.arg("status");
            running.push(("status", spawn(c, None)));
            let mut c = env.cmd();
            c.args(["--json", "list"]);
            running.push(("list", spawn(c, None)));
        }
    }
    for _ in 0..4 {
        running.push((
            "hook",
            spawn(
                env.hook_cmd("Stop", "no-such-session", &[]),
                Some(b"{}".to_vec()),
            ),
        ));
    }
    let mut adds = 0;
    for (kind, r) in running {
        let o = r.finish(CMD_TIMEOUT);
        match kind {
            "hook" => o.assert_silent_success("concurrent hook"),
            _ => {
                assert!(
                    o.status.success(),
                    "{kind} failed under contention: {}",
                    o.se()
                );
                let e = o.se().to_lowercase();
                assert!(!e.contains("locked") && !e.contains("busy"), "{kind}: {e}");
                if kind == "list" {
                    let _: Value = serde_json::from_slice(&o.stdout).unwrap();
                }
                if kind == "add" {
                    adds += 1;
                }
            }
        }
    }
    let db = env.db();
    // every hook process committed (a swallowed busy error would lose one)
    assert_eq!(
        metric_count(&db, "hook.total") - hooks_before,
        HOOKS as i64 + 4,
        "a hook's transaction was lost"
    );
    let urgent = db
        .peek_inbox(&boss)
        .unwrap()
        .iter()
        .filter(|i| i.kind == "urgent")
        .count();
    assert_eq!(urgent, HOOKS / 3, "inbox items lost");
    let all = db.list_sessions(true).unwrap();
    assert_eq!(all.len(), 2 + adds);
    let titles: HashSet<&str> = all.iter().map(|s| s.title.as_str()).collect();
    assert_eq!(titles.len(), all.len(), "duplicate titles");
    assert_eq!(db.quick_check().unwrap(), "ok");
    let kid_row = db.get_session(&kid).unwrap().unwrap();
    assert_eq!(kid_row.status_source, StatusSource::Hook);
    assert_eq!(kid_row.tool_session_id.as_deref(), Some("conv-kid"));
}

/// Many processes use a store that does not exist yet (first launch from a
/// script, TUI plus CLI at first start, ...). Repeated over fresh stores
/// because the race is narrow.
#[test]
fn first_use_of_a_fresh_store_by_many_processes_at_once() {
    let mut failures = Vec::new();
    for round in 0..60 {
        let env = Env::new();
        assert!(!env.data_dir().exists());
        let work = env.work.to_string_lossy().into_owned();
        let mut running = Vec::new();
        for i in 0..10 {
            let mut c = env.cmd();
            c.args(["add", &work, "-t", &format!("fresh-{i}")]);
            running.push(("add", spawn(c, None)));
            let mut c = env.cmd();
            c.args(["status", "--no-refresh"]);
            running.push(("status", spawn(c, None)));
            running.push((
                "hook",
                spawn(env.hook_cmd("Stop", "nobody", &[]), Some(b"{}".to_vec())),
            ));
        }
        for (kind, r) in running {
            let o = r.finish(CMD_TIMEOUT);
            if kind == "hook" {
                o.assert_silent_success("hook racing the store's creation");
            } else if !o.status.success() {
                failures.push(format!("round {round} {kind}: {}", o.se().trim()));
            }
        }
        // whatever happened, the store that exists is consistent
        let db = env.db();
        assert_eq!(db.schema_version().unwrap(), SCHEMA_VERSION);
        assert_eq!(db.quick_check().unwrap(), "ok");
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// The part of the race above that works: once the store exists, a burst
/// of first-time adds, hooks and passes from many processes all succeed.
#[test]
fn a_burst_of_processes_on_a_just_created_store_all_succeed() {
    let env = Env::new();
    env.ok(&["status", "--no-refresh"]);
    let work = env.work.to_string_lossy().into_owned();
    let mut running = Vec::new();
    for i in 0..12 {
        let mut c = env.cmd();
        c.args(["add", &work, "-t", &format!("fresh-{i}")]);
        running.push(("add", spawn(c, None)));
        running.push((
            "hook",
            spawn(env.hook_cmd("Stop", "nobody", &[]), Some(b"{}".to_vec())),
        ));
        let mut c = env.cmd();
        c.args(["status", "--no-refresh"]);
        running.push(("status", spawn(c, None)));
    }
    for (kind, r) in running {
        let o = r.finish(CMD_TIMEOUT);
        if kind == "hook" {
            o.assert_silent_success("hook");
        } else {
            assert!(o.status.success(), "{kind}: {}", o.se());
        }
    }
    let db = env.db();
    assert_eq!(db.list_sessions(true).unwrap().len(), 12);
    assert_eq!(db.quick_check().unwrap(), "ok");
}

#[test]
fn compare_and_set_never_overwrites_a_newer_write() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("cas.db");
    let db = Db::open(&p).unwrap();
    db.insert_session(&sample("s", "s")).unwrap();

    // a stale revision changes nothing and logs nothing
    assert!(
        db.set_status_if_rev("s", 0, Status::Running, StatusSource::Tmux, None, 1)
            .unwrap()
    );
    assert!(
        !db.set_status_if_rev("s", 0, Status::Idle, StatusSource::Tmux, None, 2)
            .unwrap()
    );
    assert_eq!(
        db.get_session("s").unwrap().unwrap().status,
        Status::Running
    );
    assert_eq!(db.count_events("s", "status:idle").unwrap(), 0);

    // a death recorded with a stale revision is dropped entirely
    db.mark_starting("s", None, false, 1, None, 3).unwrap();
    let r = rev(&db, "s");
    db.set_status("s", Status::Waiting, StatusSource::Hook, None, 4)
        .unwrap();
    assert!(!exit_death(&db, "s", 1, Some(r)));
    assert!(db.deaths_for("s", 5).unwrap().is_empty());
    let s = db.get_session("s").unwrap().unwrap();
    assert!(s.launch_open() && s.status == Status::Waiting);
    // ... and so is one for a launch that is no longer current
    assert!(!exit_death(&db, "s", 0, None));
    assert!(exit_death(&db, "s", 1, Some(rev(&db, "s"))));
    assert_eq!(db.deaths_for("s", 5).unwrap().len(), 1);

    // optimistic increments from 8 connections: every success is counted
    // exactly once in the revision, none is lost or doubled
    let start = rev(&db, "s");
    let wins = AtomicUsize::new(0);
    let losses = AtomicUsize::new(0);
    std::thread::scope(|sc| {
        for t in 0..8 {
            let p = p.clone();
            let (wins, losses) = (&wins, &losses);
            sc.spawn(move || {
                let db = Db::open(&p).unwrap();
                let mut mine = 0;
                while mine < 25 {
                    let r = rev(&db, "s");
                    let st = if (t + mine) % 2 == 0 {
                        Status::Running
                    } else {
                        Status::Idle
                    };
                    if db
                        .set_status_if_rev("s", r, st, StatusSource::Tmux, None, now_ms())
                        .unwrap()
                    {
                        mine += 1;
                        wins.fetch_add(1, Ordering::SeqCst);
                    } else {
                        losses.fetch_add(1, Ordering::SeqCst);
                    }
                }
            });
        }
    });
    assert_eq!(wins.load(Ordering::SeqCst), 200);
    assert_eq!(rev(&db, "s") - start, 200);

    // claims of inbox items: each item won by exactly one of 8 claimers
    db.insert_session(&sample("p", "p")).unwrap();
    for i in 0..120 {
        db.push_inbox("p", Some("s"), "done", &format!("item {i}"), i)
            .unwrap();
    }
    let ids: Vec<i64> = db.pending_wakes().unwrap().iter().map(|w| w.id).collect();
    assert_eq!(ids.len(), 120);
    let barrier = Barrier::new(8);
    let won: Vec<Vec<i64>> = std::thread::scope(|sc| {
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let (p, ids, barrier) = (p.clone(), ids.clone(), &barrier);
                sc.spawn(move || {
                    let db = Db::open(&p).unwrap();
                    barrier.wait();
                    let mut mine = Vec::new();
                    for chunk in ids.chunks(7) {
                        mine.extend(db.claim_wakes(chunk, now_ms()).unwrap());
                    }
                    mine
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let mut all: Vec<i64> = won.into_iter().flatten().collect();
    all.sort_unstable();
    assert_eq!(all, ids, "an item was claimed twice or not at all");
    assert!(db.pending_wakes().unwrap().is_empty());
}

#[test]
fn a_hook_landing_during_a_status_pass_wins() {
    let env = Env::new();
    let id = env.add("racer", &["-c", "claude"]);
    let db = env.db();
    db.set_status(&id, Status::Running, StatusSource::Hook, None, 1)
        .unwrap();
    // a pass read the row ...
    let seen = rev(&db, &id);
    // ... a hook process writes meanwhile ...
    env.hook_json("Stop", &id, &json!({}))
        .assert_silent_success("hook");
    // ... and the pass's compare-and-set must lose
    assert!(
        !db.set_status_if_rev(&id, seen, Status::Stopped, StatusSource::Tmux, None, 2)
            .unwrap()
    );
    let s = db.get_session(&id).unwrap().unwrap();
    assert_eq!(s.status, Status::Waiting);
    assert_eq!(s.status_detail.as_deref(), Some("turn-complete"));
}

#[test]
fn removing_a_session_cascades_to_its_inbox_and_deaths_and_unlinks_children() {
    let env = Env::new();
    let victim = env.add("victim", &["-c", "claude", "-g", "grp"]);
    let other = env.add("other", &[]);
    let child = env.add("child", &["--parent", "victim"]);
    let db = env.db();
    db.push_inbox(&victim, Some(&other), "done", "to victim", 1)
        .unwrap();
    db.push_inbox(&victim, None, "note", "plain", 2).unwrap();
    db.push_inbox(&other, Some(&victim), "urgent", "from victim", 3)
        .unwrap();
    for g in 1..=3 {
        db.mark_starting(&victim, None, false, g, None, now_ms())
            .unwrap();
        assert!(exit_death(&db, &victim, g, None));
    }
    exit_death(&db, &other, 0, None);
    let runtime = env.data_dir().join("runtime").join(&victim);
    std::fs::create_dir_all(&runtime).unwrap();
    std::fs::write(runtime.join("identity.md"), "x").unwrap();

    env.ok(&["rm", "victim"]);

    assert!(db.get_session(&victim).unwrap().is_none());
    let count = |sql: &str| -> i64 { db.conn().query_row(sql, [&victim], |r| r.get(0)).unwrap() };
    assert_eq!(count("SELECT COUNT(*) FROM inbox WHERE session_id = ?1"), 0);
    assert_eq!(
        count("SELECT COUNT(*) FROM session_deaths WHERE session_id = ?1"),
        0
    );
    assert_eq!(
        count("SELECT COUNT(*) FROM events WHERE session_id = ?1 AND kind = 'removed'"),
        1
    );
    assert!(!runtime.exists());
    // the child is unlinked, not deleted; others keep their rows
    assert_eq!(db.get_session(&child).unwrap().unwrap().parent_id, None);
    assert_eq!(db.deaths_for(&other, 5).unwrap().len(), 1);
    // an item the victim sent stays with its recipient
    let kept = db.peek_inbox(&other).unwrap();
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].from_session_id.as_deref(), Some(victim.as_str()));
    assert!(db.group_exists("grp").unwrap());
    let fk: i64 = db
        .conn()
        .query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(fk, 0);
}

#[test]
fn bounded_tables_stay_bounded() {
    let env = Env::new();
    let a = env.add("a", &["-c", "claude"]);
    let b = env.add("b", &[]);
    let db = env.db();

    // deaths: the newest KEEP_PER_SESSION per session survive
    let n = death::KEEP_PER_SESSION + 25;
    for g in 1..=n {
        db.mark_starting(&a, None, false, g, None, now_ms())
            .unwrap();
        assert!(exit_death(&db, &a, g, None));
    }
    for g in 1..=3 {
        db.mark_starting(&b, None, false, g, None, now_ms())
            .unwrap();
        exit_death(&db, &b, g, None);
    }
    let kept = db.deaths_for(&a, 1000).unwrap();
    assert_eq!(kept.len() as i64, death::KEEP_PER_SESSION);
    assert_eq!(kept[0].launch_gen, n);
    assert_eq!(
        kept.last().unwrap().launch_gen,
        n - death::KEEP_PER_SESSION + 1
    );
    assert_eq!(db.deaths_for(&b, 1000).unwrap().len(), 3);

    // events: gc keeps the newest EVENTS_KEEP
    let keep = agent_swarm::core::gc::EVENTS_KEEP;
    db.write(|tx| {
        for i in 0..(keep + 500) {
            tx.execute(
                "INSERT INTO events (session_id, kind, detail, created_at) VALUES (NULL, 'filler', NULL, ?1)",
                [i],
            )?;
        }
        Ok(())
    })
    .unwrap();
    let total = db.event_count().unwrap();
    let newest: i64 = db
        .conn()
        .query_row("SELECT MAX(id) FROM events", [], |r| r.get(0))
        .unwrap();
    let dry = env.json(&["gc", "--dry-run"]);
    assert_eq!(dry["events_pruned"], total - keep);
    assert_eq!(db.event_count().unwrap(), total, "a dry run pruned events");
    let real = env.json(&["gc"]);
    assert_eq!(real["events_pruned"], total - keep);
    assert_eq!(db.event_count().unwrap(), keep);
    let still: i64 = db
        .conn()
        .query_row("SELECT COUNT(*) FROM events WHERE id = ?1", [newest], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(still, 1, "gc dropped the newest event");

    // metrics: one row per operation, however many hooks run
    env.hook_json("Stop", &a, &json!({}))
        .assert_silent_success("hook");
    let names = |db: &Db| -> BTreeSet<String> {
        db.list_metrics()
            .unwrap()
            .into_iter()
            .map(|m| m.name)
            .collect()
    };
    let after_one = names(&db);
    let count_one = metric_count(&db, "hook.total");
    for i in 0..30 {
        let ev = [
            "Stop",
            "PreToolUse",
            "SessionStart",
            "Notification",
            "SessionEnd",
        ][i % 5];
        let sid = if i % 2 == 0 {
            a.as_str()
        } else {
            "unknown-session"
        };
        env.hook_json(ev, sid, &json!({"session_id": format!("conv-{i}")}))
            .assert_silent_success("hook");
    }
    assert_eq!(names(&db), after_one, "metrics grew new rows");
    assert_eq!(metric_count(&db, "hook.total") - count_one, 30);
}

#[test]
fn titles_stay_unique_under_concurrent_renames_and_adds() {
    let env = Env::new();
    let work = env.work.to_string_lossy().into_owned();
    for i in 0..10 {
        env.add(&format!("s{i}"), &[]);
    }
    // renaming to its own title is not a conflict
    env.ok(&["rename", "s0", "s0"]);
    let mut running = Vec::new();
    for i in 0..10 {
        let mut c = env.cmd();
        c.args(["rename", &format!("s{i}"), "shared"]);
        running.push(spawn(c, None));
    }
    for _ in 0..5 {
        let mut c = env.cmd();
        c.args(["add", &work, "-t", "shared"]);
        running.push(spawn(c, None));
    }
    let outs: Vec<Out> = running.into_iter().map(|r| r.finish(CMD_TIMEOUT)).collect();
    let winners = outs.iter().filter(|o| o.status.success()).count();
    assert_eq!(winners, 1, "exactly one may get the title");
    for o in outs.iter().filter(|o| !o.status.success()) {
        assert_eq!(o.code(), Some(1));
        assert!(o.se().contains("already exists"), "{}", o.se());
    }
    let list = env.json(&["list", "--no-refresh"]);
    let titles: Vec<&str> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["title"].as_str().unwrap())
        .collect();
    let unique: HashSet<&&str> = titles.iter().collect();
    assert_eq!(unique.len(), titles.len(), "{titles:?}");
    assert_eq!(titles.iter().filter(|t| **t == "shared").count(), 1);

    // in-process: defaulted titles from 16 connections are dense and unique
    let p = env.db_path();
    let barrier = Barrier::new(16);
    let got: BTreeSet<String> = std::thread::scope(|sc| {
        let handles: Vec<_> = (0..16)
            .map(|i| {
                let (p, barrier) = (p.clone(), &barrier);
                sc.spawn(move || {
                    let db = Db::open(&p).unwrap();
                    barrier.wait();
                    db.insert_session_titled(sample(&format!("dd-{i}"), "dense"), true)
                        .unwrap()
                        .title
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let want: BTreeSet<String> = std::iter::once("dense".to_string())
        .chain((2..=16).map(|n| format!("dense-{n}")))
        .collect();
    assert_eq!(got, want);
}

// ===========================================================================
// Config
// ===========================================================================

fn default_config_json() -> Value {
    json!({
        "default_tool": "claude",
        "tmux": {
            "socket_name": "agent-swarm",
            "binary": "tmux",
            "history_limit": 50000,
            "detach_key": "C-q",
            "command_timeout_ms": 5000,
            "width": 200,
            "height": 50,
            "send_enter_delay_ms": 100,
            "load_user_config": true,
            "launch_as": "auto",
            "protect_panes": false
        },
        "status": {"interval_ms": 1000},
        "log": {"level": "info", "max_size_mb": 10, "max_files": 1},
        "inbox": {"wake_parents": false},
        "notify": {
            "desktop": false,
            "timeout_ms": 5000,
            "sound": "",
            "volume": 100,
            "events": ["done", "input", "error"],
            "when_attached": false,
            "player": []
        },
        "tui": {"theme": "agent-deck"},
        "accounts": {},
        "tools": {}
    })
}

#[test]
fn without_a_config_file_every_key_has_its_documented_default() {
    let env = Env::bare();
    assert_eq!(env.json(&["config", "show"]), default_config_json());
    assert_eq!(
        serde_json::to_value(Config::default()).unwrap(),
        default_config_json()
    );
    let p = env.json(&["config", "path"]);
    assert_eq!(p["path"], env.config_file().to_string_lossy().as_ref());
    assert_eq!(p["exists"], false);
    assert_eq!(
        env.ok(&["config", "path"]).trim(),
        env.config_file().to_string_lossy()
    );
    // reading the config creates nothing anywhere
    for d in [env.config_dir(), env.data_dir(), env.cache_dir()] {
        assert!(!d.exists(), "{} was created", d.display());
    }
    // an empty file is the same as no file
    env.write_config("");
    assert_eq!(env.json(&["config", "show"]), default_config_json());
    assert_eq!(env.json(&["config", "path"])["exists"], true);
}

#[test]
fn every_config_key_is_read_and_round_trips_through_config_show() {
    let env = Env::bare();
    let tmux = env.fake_tmux().display().to_string();
    let text = format!(
        r#"default_tool = "aider"
default_account = "work"

[tmux]
socket_name = "xdb.every-key_1"
binary = "{tmux}"
history_limit = 1234
detach_key = "M-x"
command_timeout_ms = 2500
width = 120
height = 40
send_enter_delay_ms = 7
load_user_config = false
launch_as = "direct"
protect_panes = true

[status]
interval_ms = 250

[log]
level = "debug"
max_size_mb = 3
max_files = 4

[inbox]
wake_parents = true

[notify]
desktop = true
timeout_ms = 3000
sound = "complete"
input_sound = "~/sounds/bell.wav"
volume = 35
events = ["input", "error"]
when_attached = true
player = ["mpv", "--really-quiet"]

[tui]
theme = "terminal"

[accounts.work]
claude_config_dir = "~/.claude-work"
env = {{ TOKEN_NAME = "x", "WITH SPACE" = "a\"b" }}

[accounts.personal]

[tools.aider]
command = "aider"
args = ["--no-auto-commits", "two words"]
env = {{ K = "v" }}

[tools.shell]
command = ""
"#
    );
    env.write_config(&text);
    let want = json!({
        "default_tool": "aider",
        "default_account": "work",
        "tmux": {
            "socket_name": "xdb.every-key_1",
            "binary": tmux,
            "history_limit": 1234,
            "detach_key": "M-x",
            "command_timeout_ms": 2500,
            "width": 120,
            "height": 40,
            "send_enter_delay_ms": 7,
            "load_user_config": false,
            "launch_as": "direct",
            "protect_panes": true
        },
        "status": {"interval_ms": 250},
        "log": {"level": "debug", "max_size_mb": 3, "max_files": 4},
        "inbox": {"wake_parents": true},
        "notify": {
            "desktop": true,
            "timeout_ms": 3000,
            "sound": "complete",
            "input_sound": "~/sounds/bell.wav",
            "volume": 35,
            "events": ["input", "error"],
            "when_attached": true,
            "player": ["mpv", "--really-quiet"]
        },
        "tui": {"theme": "terminal"},
        "accounts": {
            "personal": {"env": {}},
            "work": {"claude_config_dir": "~/.claude-work", "env": {"TOKEN_NAME": "x", "WITH SPACE": "a\"b"}}
        },
        "tools": {
            "aider": {"command": "aider", "args": ["--no-auto-commits", "two words"], "env": {"K": "v"}},
            "shell": {"command": "", "args": [], "env": {}}
        }
    });
    assert_eq!(env.json(&["config", "show"]), want);
    // the TOML `config show` prints is a valid config with the same values
    let shown = env.ok(&["config", "show"]);
    assert_eq!(
        Config::parse(&shown).unwrap(),
        Config::parse(&text).unwrap(),
        "{shown}"
    );
    // writing it back gives the same effective config
    env.write_config(&shown);
    assert_eq!(env.json(&["config", "show"]), want);
}

#[test]
fn the_readme_configuration_example_parses_and_documents_every_key() {
    let readme =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("README.md")).unwrap();
    let section = &readme[readme.find("## Configuration").unwrap()..];
    let open = section.find("```toml\n").unwrap() + "```toml\n".len();
    let block = &section[open..open + section[open..].find("```").unwrap()];
    let cfg = Config::parse(block).unwrap_or_else(|e| panic!("README example: {e}\n{block}"));
    assert_eq!(cfg.accounts.len(), 2);
    let defaults = serde_json::to_value(Config::default()).unwrap();
    let mut keys = vec!["default_tool".to_string(), "default_account".to_string()];
    for table in ["tmux", "status", "log", "inbox", "tui"] {
        keys.extend(defaults[table].as_object().unwrap().keys().cloned());
    }
    for key in keys {
        assert!(
            block.contains(&format!("{key} =")),
            "README's config example does not document `{key}`"
        );
    }
    // the template written by `config init` parses too
    let t = Config::parse(TEMPLATE).unwrap();
    assert_eq!(t.tmux, Config::default().tmux);
}

/// `doctor` names the TUI's theme and why it is not the configured one; a
/// `[tui] theme` that names no theme is a warning (the default applies),
/// never a config error.
#[test]
fn doctor_shows_the_tui_theme_and_warns_about_an_unknown_one() {
    let env = Env::bare();
    let base = format!(
        "default_tool = \"shell\"\n[tmux]\nsocket_name = \"{}\"\nbinary = \"{}\"\n",
        env.socket,
        env.fake_tmux().display()
    );
    let theme = |extra: &str, vars: &[(&str, Option<&str>)]| -> Vec<(String, String)> {
        env.write_config(&format!("{base}{extra}"));
        let mut c = env.cmd();
        c.args(["--json", "doctor"]);
        for (k, v) in vars {
            match v {
                Some(v) => c.env(k, v),
                None => c.env_remove(k),
            };
        }
        let o = run(c, None);
        let d: Value = serde_json::from_slice(&o.stdout).unwrap();
        d["checks"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|c| c["name"] == "theme")
            .map(|c| (c["level"].to_string(), c["message"].to_string()))
            .collect()
    };
    let check = |level: &str, msg: &str| (format!("{level:?}"), format!("{msg:?}"));
    let deck = "agent-deck: Tokyo Night in 24-bit colour, on its own background";
    let truecolor = [("NO_COLOR", None), ("COLORTERM", Some("truecolor"))];
    assert_eq!(theme("", &truecolor), [check("ok", deck)]);
    // NO_COLOR (these tests set it) and terminals without 24-bit colour
    assert_eq!(
        theme("", &[]),
        [check(
            "info",
            "terminal instead of agent-deck: NO_COLOR is set"
        )]
    );
    assert_eq!(
        theme("", &[("NO_COLOR", None), ("COLORTERM", Some("256color"))]),
        [check(
            "info",
            "terminal instead of agent-deck: the terminal does not advertise 24-bit colour \
             (COLORTERM is not truecolor or 24bit)"
        )]
    );
    assert_eq!(
        theme("[tui]\ntheme = \"terminal\"\n", &truecolor),
        [check(
            "ok",
            "terminal: the terminal's own palette and background"
        )]
    );
    assert_eq!(
        theme("[tui]\ntheme = \"neon\"\n", &truecolor),
        [
            check(
                "warn",
                "[tui] theme: unknown theme 'neon' (expected agent-deck or terminal); \
                 using 'agent-deck'"
            ),
            check("ok", deck)
        ]
    );
    // the config itself is fine
    assert!(env.ok(&["config", "show"]).contains("theme = \"neon\""));
}

#[test]
fn unknown_keys_are_rejected_with_file_line_column_and_the_valid_keys() {
    let env = Env::bare();
    let cases = [
        ("bogus = 1\n", "bogus", 1),
        ("default_tools = \"shell\"\n", "default_tools", 1),
        ("[tmux]\nsocket = \"x\"\n", "socket", 2),
        ("[status]\ninterval = 500\n", "interval", 2),
        ("[log]\nlevels = \"info\"\n", "levels", 2),
        ("[inbox]\nwake_parent = true\n", "wake_parent", 2),
        ("[accounts.w]\nconfig_dir = \"~/x\"\n", "config_dir", 2),
        ("[tools.x]\ncommand = \"x\"\narg = []\n", "arg", 3),
        ("\n\n[tmuxx]\nx = 1\n", "tmuxx", 3),
    ];
    let path = env.config_file().display().to_string();
    for (text, key, line) in cases {
        env.write_config(text);
        for args in [vec!["list", "--no-refresh"], vec!["config", "show"]] {
            let err = env.fail(&args);
            for needle in [
                path.as_str(),
                &format!("line {line}"),
                "column",
                &format!("unknown field `{key}`"),
            ] {
                assert!(
                    err.contains(needle),
                    "{text:?} {args:?}: missing {needle:?} in\n{err}"
                );
            }
            // serde lists the valid keys: "expected `a`", "`a` or `b`", "one of ..."
            assert!(
                err.contains("expected `") || err.contains("expected one of `"),
                "{text:?}: no valid keys listed in\n{err}"
            );
        }
        assert!(
            !env.db_path().exists(),
            "{text:?}: a store was created despite the bad config"
        );
    }
}

#[test]
fn wrongly_typed_or_out_of_range_values_are_rejected_cleanly() {
    let env = Env::bare();
    let cases = [
        ("[tmux]\nhistory_limit = \"lots\"\n", "history_limit"),
        ("[tmux]\nhistory_limit = -1\n", "history_limit"),
        ("[tmux]\nhistory_limit = 1.5\n", "history_limit"),
        ("[tmux]\nwidth = 70000\n", "width"),
        ("[tmux]\nheight = true\n", "height"),
        ("[tmux]\nload_user_config = \"yes\"\n", "load_user_config"),
        ("[tmux]\nlaunch_as = 1\n", "launch_as"),
        ("[tmux]\nprotect_panes = 1\n", "protect_panes"),
        (
            "[tmux]\ncommand_timeout_ms = 18446744073709551616\n",
            "command_timeout_ms",
        ),
        ("[tmux]\nwidth = 100\nwidth = 120\n", "width"),
        ("[status]\ninterval_ms = -5\n", "interval_ms"),
        ("[log]\nlevel = 3\n", "level"),
        ("[log]\nmax_files = -1\n", "max_files"),
        ("[inbox]\nwake_parents = \"true\"\n", "wake_parents"),
        ("[accounts]\nw = \"str\"\n", "w"),
        ("[accounts.w]\nenv = [\"a\"]\n", "env"),
        ("[accounts.w]\nenv = { A = 1 }\n", "A"),
        ("[tools.x]\ncommand = \"x\"\nargs = \"x\"\n", "args"),
        ("default_tool = 5\n", "default_tool"),
        ("tmux = 5\n", "tmux"),
        ("[tmux\n", "tmux"),
    ];
    let path = env.config_file().display().to_string();
    for (text, key) in cases {
        env.write_config(text);
        let err = env.fail(&["config", "show"]);
        assert!(
            err.contains(&path) && err.contains(key) && err.contains("config error"),
            "{text:?}: {err}"
        );
    }
    env.write_config("[tmux]\nlaunch_as = \"systemd\"\n");
    let err = env.fail(&["config", "show"]);
    for v in ["`auto`", "`scope`", "`direct`"] {
        assert!(err.contains(v), "{err}");
    }
    // unreadable, non-UTF-8 and directory config files: clear errors
    std::fs::write(env.config_file(), b"default_tool = \"\xff\"\n").unwrap();
    let err = env.fail(&["config", "show"]);
    assert!(err.contains(&path), "{err}");
    std::fs::remove_file(env.config_file()).unwrap();
    std::fs::create_dir(env.config_file()).unwrap();
    let err = env.fail(&["config", "show"]);
    assert!(err.contains(&path), "{err}");
    std::fs::remove_dir(env.config_file()).unwrap();
    if perms_apply() {
        env.write_config("default_tool = \"shell\"\n");
        std::fs::set_permissions(env.config_file(), std::fs::Permissions::from_mode(0o000))
            .unwrap();
        let err = env.fail(&["config", "show"]);
        assert!(err.contains(&path) && err.contains("ermission"), "{err}");
        std::fs::set_permissions(env.config_file(), std::fs::Permissions::from_mode(0o600))
            .unwrap();
    }
}

#[test]
fn semantic_limits_are_enforced_exactly_at_their_boundaries() {
    let ok = |t: &str| {
        if let Err(e) = Config::parse(t) {
            panic!("{t:?} should be accepted: {e}");
        }
    };
    let bad = |t: &str, needle: &str| match Config::parse(t) {
        Ok(_) => panic!("{t:?} should be rejected"),
        Err(e) => assert!(e.contains(needle), "{t:?}: {e}"),
    };
    let s64 = "s".repeat(64);
    let s65 = "s".repeat(65);
    ok(&format!("[tmux]\nsocket_name = \"{s64}\""));
    bad(&format!("[tmux]\nsocket_name = \"{s65}\""), "socket_name");
    ok("[tmux]\nsocket_name = \"a.b-c_D9\"");
    bad("[tmux]\nsocket_name = \"default\"", "default");
    bad("[tmux]\nsocket_name = \"\"", "socket_name");
    bad("[tmux]\nsocket_name = \"a b\"", "socket_name");
    bad("[tmux]\nsocket_name = \"../x\"", "socket_name");
    bad("[tmux]\nbinary = \"  \"", "binary");
    ok("[tmux]\nhistory_limit = 1");
    bad("[tmux]\nhistory_limit = 0", "history_limit");
    ok("[tmux]\ndetach_key = \"M-x\"");
    bad("[tmux]\ndetach_key = \"C q\"", "detach_key");
    bad("[tmux]\ndetach_key = \"\"", "detach_key");
    ok("[tmux]\ncommand_timeout_ms = 100");
    bad("[tmux]\ncommand_timeout_ms = 99", "command_timeout_ms");
    ok("[tmux]\ncommand_timeout_ms = 18446744073709551615");
    ok("[tmux]\nwidth = 20\nheight = 5");
    bad("[tmux]\nwidth = 19", "width");
    bad("[tmux]\nheight = 4", "height");
    ok("[tmux]\nwidth = 65535\nheight = 65535");
    ok("[status]\ninterval_ms = 100");
    bad("[status]\ninterval_ms = 99", "interval_ms");
    for level in ["error", "WARN", "warning", "Info", "debug", "trace", "off"] {
        ok(&format!("[log]\nlevel = \"{level}\""));
    }
    bad("[log]\nlevel = \"verbose\"", "level");
    ok("[log]\nmax_size_mb = 1\nmax_files = 0");
    bad("[log]\nmax_size_mb = 0", "max_size_mb");
    ok("[tools.my-tool_2]\ncommand = \"x\"");
    bad("[tools.\"a.b\"]\ncommand = \"x\"", "tools.a.b");
    bad("[tools.\"\"]\ncommand = \"x\"", "tool names");
    bad("[tools.x]\ncommand = \"  \"", "command");
    bad("[tools.claude]\ncommand = \"\"", "command");
    ok("[tools.shell]\ncommand = \"\"");
    bad("[accounts.\"x y\"]\n", "account names");
    bad(
        "[accounts.w]\nclaude_config_dir = \" \"",
        "claude_config_dir",
    );
    bad("default_account = \"nope\"", "default_account");
    ok("default_account = \"w\"\n[accounts.w]\n");
    bad("default_tool = \"aider\"", "unknown tool");
    ok("default_tool = \"aider\"\n[tools.aider]\ncommand = \"aider\"");
    ok("default_tool = \"shell\"");
}

#[test]
fn an_absurd_but_valid_timeout_does_not_crash_a_status_pass() {
    let env = Env::bare();
    env.write_config(&format!(
        "default_tool = \"shell\"\n[tmux]\nsocket_name = \"{}\"\nbinary = \"{}\"\n\
         command_timeout_ms = 18446744073709551615\nwidth = 65535\nheight = 65535\n\
         history_limit = 4294967295\nsend_enter_delay_ms = 0\n\
         [status]\ninterval_ms = 18446744073709551615\n\
         [log]\nmax_size_mb = 18446744073709551615\nmax_files = 4294967294\n",
        env.socket,
        env.fake_tmux().display()
    ));
    env.add("big", &[]);
    assert_eq!(env.json(&["list"]).as_array().unwrap().len(), 1);
    let d: Value = serde_json::from_slice(&env.out(&["--json", "doctor"]).stdout).unwrap();
    assert!(
        d["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "tmux" && c["level"] == "ok"),
        "{d:#}"
    );
}

#[test]
fn doctor_survives_the_largest_accepted_max_files() {
    let env = Env::bare();
    env.write_config(&format!(
        "default_tool = \"shell\"\n[tmux]\nsocket_name = \"{}\"\nbinary = \"{}\"\n[log]\nmax_files = 4294967295\n",
        env.socket,
        env.fake_tmux().display()
    ));
    let o = env.out(&["--json", "doctor"]);
    assert!(!o.se().contains("panicked"), "{}", o.se());
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    let log = v["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "log")
        .unwrap()
        .clone();
    assert!(
        log["message"].as_str().unwrap().ends_with("x 4294967296)"),
        "{log:#}"
    );
}

#[test]
fn log_rotation_with_a_huge_max_files_does_not_hang() {
    let env = Env::bare();
    env.write_config(&format!(
        "default_tool = \"shell\"\n[tmux]\nsocket_name = \"{}\"\nbinary = \"{}\"\n[log]\nmax_size_mb = 1\nmax_files = 4294967295\n",
        env.socket,
        env.fake_tmux().display()
    ));
    let logs = env.cache_dir().join("logs");
    std::fs::create_dir_all(&logs).unwrap();
    std::fs::write(logs.join("agent-swarm.log"), vec![b'x'; 1_100_000]).unwrap();
    let mut c = env.cmd();
    c.arg("add").arg(&env.work).args(["-t", "rotate"]);
    let mut r = spawn(c, None);
    let start = Instant::now();
    while !r.exited() {
        if start.elapsed() > Duration::from_secs(10) {
            let _ = r.child.kill();
            let _ = r.child.wait();
            panic!("`add` was still rotating the log after 10 s");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(r.finish(CMD_TIMEOUT).status.success());
}

#[test]
fn an_invalid_agent_swarm_socket_env_never_reaches_another_server() {
    let env = Env::new();
    let calls = |sock_env: Option<&str>| -> Vec<String> {
        let _ = std::fs::remove_file(env.tmux_log());
        let mut c = env.cmd();
        match sock_env {
            Some(s) => c.env("AGENT_SWARM_SOCKET", s),
            None => c.env_remove("AGENT_SWARM_SOCKET"),
        };
        c.args(["--json", "list"]);
        let o = run(c, None);
        assert!(o.status.success(), "{}", o.se());
        std::fs::read_to_string(env.tmux_log())
            .unwrap_or_default()
            .lines()
            .filter(|l| *l != "-V")
            .map(str::to_string)
            .collect()
    };
    let long = "x".repeat(65);
    for bad in [
        Some("default"),
        Some("a/b"),
        Some(""),
        Some(long.as_str()),
        None,
    ] {
        let lines = calls(bad);
        assert!(!lines.is_empty(), "{bad:?}: no tmux call at all?");
        for l in &lines {
            assert!(
                l.starts_with(&format!("-L {} ", env.socket)),
                "AGENT_SWARM_SOCKET={bad:?} led to: {l}"
            );
            assert!(!l.contains("-L default"), "{l}");
        }
    }
    let lines = calls(Some("xdb-other-socket"));
    assert!(
        lines.iter().all(|l| l.starts_with("-L xdb-other-socket ")),
        "{lines:?}"
    );
}

#[test]
fn tilde_expansion_rules() {
    let h = Path::new("/home/someone");
    assert_eq!(expand_tilde("~", Some(h)), PathBuf::from("/home/someone"));
    assert_eq!(
        expand_tilde("~/x/y", Some(h)),
        PathBuf::from("/home/someone/x/y")
    );
    assert_eq!(expand_tilde("~/", Some(h)), PathBuf::from("/home/someone/"));
    // only the current user's home; everything else is literal
    for lit in ["~other/x", "/abs/~/x", "rel/x", "$HOME/x", "~~/x", ""] {
        assert_eq!(expand_tilde(lit, Some(h)), PathBuf::from(lit), "{lit}");
    }
    assert_eq!(expand_tilde("~/x", None), PathBuf::from("~/x"));

    let cfg = Config::parse(
        "[accounts.a]\nclaude_config_dir = \"~/.claude-a\"\n[accounts.b]\nclaude_config_dir = \"/abs\"\n[accounts.c]\n",
    )
    .unwrap();
    assert_eq!(
        cfg.account_claude_dir("a", Some(h)),
        Some(PathBuf::from("/home/someone/.claude-a"))
    );
    assert_eq!(
        cfg.account_claude_dir("b", Some(h)),
        Some(PathBuf::from("/abs"))
    );
    assert_eq!(cfg.account_claude_dir("c", Some(h)), None);
    assert_eq!(cfg.account_claude_dir("missing", Some(h)), None);

    // `add` expands a leading ~ against $HOME
    let env = Env::new();
    let proj = env.home().join("proj");
    std::fs::create_dir_all(&proj).unwrap();
    env.ok(&["add", "~/proj", "-t", "tilde"]);
    assert_eq!(
        env.show("tilde")["path"],
        proj.canonicalize().unwrap().to_string_lossy().as_ref()
    );
    env.ok(&["add", "~", "-t", "home"]);
    assert_eq!(
        env.show("home")["path"],
        env.home()
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .as_ref()
    );
    let err = env.fail(&["add", "~nobody-xdb/x", "-t", "other"]);
    assert!(err.contains("~nobody-xdb/x"), "{err}");
}

#[test]
fn tmux_binary_expands_a_leading_tilde_like_tool_commands() {
    let env = Env::bare();
    let home_bin = env.home().join("bin");
    std::fs::create_dir_all(&home_bin).unwrap();
    write_exec(&home_bin.join("my-tmux"), FAKE_TMUX);
    env.write_config(&format!(
        "default_tool = \"shell\"\n[tmux]\nsocket_name = \"{}\"\nbinary = \"~/bin/my-tmux\"\n",
        env.socket
    ));
    let d: Value = serde_json::from_slice(&env.out(&["--json", "doctor"]).stdout).unwrap();
    let tmux = d["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "tmux")
        .unwrap()
        .clone();
    assert_eq!(tmux["level"], "ok", "{tmux:#}");
    let o = env.out(&["list"]);
    assert!(o.status.success() && o.se().is_empty(), "{}", o.se());
}

fn run_with_umask(env: &Env, umask: &str, args: &[&str]) -> Out {
    let mut c = env.cmd_program("/bin/sh");
    c.args(["-c", &format!("umask {umask}; exec \"$0\" \"$@\""), BIN])
        .args(args);
    run(c, None)
}

fn tmp_leftovers(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.contains(".tmp-"))
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn config_init_is_atomic_honours_the_umask_and_refuses_to_clobber() {
    let env = Env::bare();
    assert!(!env.config_dir().exists());
    let o = run_with_umask(&env, "077", &["config", "init"]);
    assert!(o.status.success(), "{}", o.se());
    assert_eq!(
        std::fs::read_to_string(env.config_file()).unwrap(),
        TEMPLATE
    );
    assert_eq!(mode(&env.config_file()), 0o600);
    assert_eq!(mode(&env.config_dir()), 0o700);
    // what it wrote is the documented default (plus the claude tool entry)
    let shown = env.json(&["config", "show"]);
    let mut want = default_config_json();
    want["tools"] = json!({"claude": {"command": "claude", "args": [], "env": {}}});
    assert_eq!(shown, want);

    // never clobbers without --force
    std::fs::write(env.config_file(), "default_tool = \"shell\" # mine\n").unwrap();
    let err = env.fail(&["config", "init"]);
    assert!(
        err.contains("already exists") && err.contains("--force"),
        "{err}"
    );
    assert_eq!(
        std::fs::read_to_string(env.config_file()).unwrap(),
        "default_tool = \"shell\" # mine\n"
    );
    let o = run_with_umask(&env, "022", &["config", "init", "--force"]);
    assert!(o.status.success(), "{}", o.se());
    assert_eq!(
        std::fs::read_to_string(env.config_file()).unwrap(),
        TEMPLATE
    );
    assert_eq!(mode(&env.config_file()) & 0o022, 0, "group/world writable");
    assert!(tmp_leftovers(&env.config_dir()).is_empty());

    // concurrent --force writers: a reader never sees a partial file
    std::fs::write(env.config_file(), "# original\n").unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let reader = {
        let (stop, file) = (stop.clone(), env.config_file());
        std::thread::spawn(move || {
            let mut reads = 0usize;
            while !stop.load(Ordering::SeqCst) {
                let t = std::fs::read_to_string(&file).unwrap();
                assert!(t == "# original\n" || t == TEMPLATE, "torn read: {t:?}");
                reads += 1;
            }
            reads
        })
    };
    let writers: Vec<Running> = (0..12)
        .map(|_| {
            let mut c = env.cmd();
            c.args(["config", "init", "--force"]);
            spawn(c, None)
        })
        .collect();
    for w in writers {
        assert!(w.finish(CMD_TIMEOUT).status.success());
    }
    stop.store(true, Ordering::SeqCst);
    assert!(reader.join().unwrap() > 0);
    assert_eq!(
        std::fs::read_to_string(env.config_file()).unwrap(),
        TEMPLATE
    );
    assert!(tmp_leftovers(&env.config_dir()).is_empty());

    // a directory where the file should be: refused, left alone
    std::fs::remove_file(env.config_file()).unwrap();
    std::fs::create_dir(env.config_file()).unwrap();
    std::fs::write(env.config_file().join("keep"), "x").unwrap();
    let err = env.fail(&["config", "init", "--force"]);
    assert!(
        err.contains(&env.config_file().display().to_string()),
        "{err}"
    );
    assert!(env.config_file().join("keep").exists());
    assert!(tmp_leftovers(&env.config_dir()).is_empty());
    std::fs::remove_dir_all(env.config_file()).unwrap();

    // a read-only config dir: a clear error and no temp files
    if perms_apply() {
        std::fs::set_permissions(env.config_dir(), std::fs::Permissions::from_mode(0o555)).unwrap();
        let o = env.out(&["config", "init"]);
        // restore first, so a failed assertion cannot leave an undeletable dir
        std::fs::set_permissions(env.config_dir(), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(o.code(), Some(1), "{}", o.se());
        assert!(
            o.se().contains(&env.config_file().display().to_string()),
            "{}",
            o.se()
        );
        assert!(!env.config_file().exists());
        assert!(tmp_leftovers(&env.config_dir()).is_empty());
    }
}

#[test]
fn config_path_follows_the_override_then_xdg_then_home() {
    let env = Env::bare();
    let path_with = |set: &[(&str, &str)], remove: &[&str]| -> Out {
        let mut c = env.cmd();
        for k in remove {
            c.env_remove(k);
        }
        for (k, v) in set {
            c.env(k, v);
        }
        c.args(["config", "path"]);
        run(c, None)
    };
    let xdg = env.path("xdg");
    let xdg_s = xdg.to_string_lossy().into_owned();
    let o = path_with(
        &[("XDG_CONFIG_HOME", xdg_s.as_str())],
        &["AGENT_SWARM_CONFIG_DIR"],
    );
    assert_eq!(
        o.so().trim(),
        xdg.join("agent-swarm/config.toml").to_string_lossy()
    );
    // an empty override counts as unset
    let o = path_with(
        &[
            ("XDG_CONFIG_HOME", xdg_s.as_str()),
            ("AGENT_SWARM_CONFIG_DIR", ""),
        ],
        &[],
    );
    assert_eq!(
        o.so().trim(),
        xdg.join("agent-swarm/config.toml").to_string_lossy()
    );
    // a relative XDG_CONFIG_HOME is ignored (XDG spec)
    let o = path_with(
        &[("XDG_CONFIG_HOME", "relative/xdg")],
        &["AGENT_SWARM_CONFIG_DIR"],
    );
    assert_eq!(
        o.so().trim(),
        env.home()
            .join(".config/agent-swarm/config.toml")
            .to_string_lossy()
    );
    // nothing to go on: a clear error, not a guess
    let o = path_with(&[], &["AGENT_SWARM_CONFIG_DIR", "HOME"]);
    assert_eq!(o.code(), Some(1));
    assert!(
        o.se().contains("could not determine the config directory"),
        "{}",
        o.se()
    );
    // none of this created anything
    assert!(!xdg.exists());
    assert!(!env.home().join(".config").exists());
}

// ===========================================================================
// agent-deck importer
// ===========================================================================

/// agent-deck 1.16's tables (as in tests/import.rs).
const DECK_SCHEMA: &str = r#"
CREATE TABLE metadata (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE instances (
    id              TEXT PRIMARY KEY,
    title           TEXT NOT NULL,
    project_path    TEXT NOT NULL,
    group_path      TEXT NOT NULL DEFAULT 'my-sessions',
    sort_order      INTEGER NOT NULL DEFAULT 0,
    command         TEXT NOT NULL DEFAULT '',
    wrapper         TEXT NOT NULL DEFAULT '',
    tool            TEXT NOT NULL DEFAULT 'shell',
    status          TEXT NOT NULL DEFAULT 'error',
    tmux_session     TEXT NOT NULL DEFAULT '',
    tmux_socket_name TEXT NOT NULL DEFAULT '',
    created_at      INTEGER NOT NULL,
    last_accessed   INTEGER NOT NULL DEFAULT 0,
    parent_session_id TEXT NOT NULL DEFAULT '',
    is_conductor            INTEGER NOT NULL DEFAULT 0,
    no_transition_notify    INTEGER NOT NULL DEFAULT 0,
    title_locked            INTEGER NOT NULL DEFAULT 0,
    worktree_path     TEXT NOT NULL DEFAULT '',
    worktree_repo     TEXT NOT NULL DEFAULT '',
    worktree_branch   TEXT NOT NULL DEFAULT '',
    account           TEXT NOT NULL DEFAULT '',
    archived_at       INTEGER NOT NULL DEFAULT 0,
    auto_name              INTEGER NOT NULL DEFAULT 0,
    auto_name_description  TEXT NOT NULL DEFAULT '',
    pin             TEXT NOT NULL DEFAULT '',
    last_sent_at    INTEGER NOT NULL DEFAULT 0,
    tool_data       TEXT NOT NULL DEFAULT '{}',
    acknowledged    INTEGER NOT NULL DEFAULT 0,
    acknowledged_at INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE groups (
    path           TEXT PRIMARY KEY,
    name           TEXT NOT NULL,
    expanded       INTEGER NOT NULL DEFAULT 1,
    sort_order     INTEGER NOT NULL DEFAULT 0,
    default_path   TEXT NOT NULL DEFAULT '',
    max_concurrent INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE session_links (
    session_id    TEXT NOT NULL,
    harness       TEXT NOT NULL,
    native_id     TEXT NOT NULL,
    host          TEXT NOT NULL DEFAULT '',
    authoritative INTEGER NOT NULL DEFAULT 0,
    first_seen    INTEGER NOT NULL,
    last_seen     INTEGER NOT NULL,
    PRIMARY KEY (session_id, harness, native_id)
);
"#;

/// The same columns without types or constraints: NULLs and odd types fit.
const LOOSE_DECK_SCHEMA: &str = r#"
CREATE TABLE instances (id, title, project_path, group_path, sort_order, command, tool, status,
    created_at, last_accessed, parent_session_id, is_conductor, account, archived_at, tool_data);
CREATE TABLE groups (path, name, expanded, sort_order);
"#;

fn deck_db(path: &Path, journal: &str, schema: &str) -> Connection {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let c = Connection::open(path).unwrap();
    let mode: String = c
        .query_row(&format!("PRAGMA journal_mode={journal}"), [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode.to_lowercase(), journal);
    c.execute_batch(schema).unwrap();
    c
}

fn put(c: &Connection, table: &str, cols: &[(&str, Sql)]) {
    let names: Vec<&str> = cols.iter().map(|(n, _)| *n).collect();
    let marks: Vec<String> = (1..=cols.len()).map(|i| format!("?{i}")).collect();
    c.execute(
        &format!(
            "INSERT INTO {table} ({}) VALUES ({})",
            names.join(", "),
            marks.join(", ")
        ),
        rusqlite::params_from_iter(cols.iter().map(|(_, v)| v)),
    )
    .unwrap();
}

fn tv(s: &str) -> Sql {
    Sql::Text(s.to_string())
}

fn iv(n: i64) -> Sql {
    Sql::Integer(n)
}

/// An `instances` row: id, title, path, created_at 1_700_000_000, then
/// `extra` (overriding).
fn deck_instance(c: &Connection, id: &str, title: &str, path: &Path, extra: &[(&str, Sql)]) {
    let mut cols: Vec<(&str, Sql)> = vec![
        ("id", tv(id)),
        ("title", tv(title)),
        ("project_path", tv(&path.to_string_lossy())),
        ("created_at", iv(1_700_000_000)),
    ];
    for (k, v) in extra {
        match cols.iter_mut().find(|c| c.0 == *k) {
            Some(slot) => slot.1 = v.clone(),
            None => cols.push((k, v.clone())),
        }
    }
    put(c, "instances", &cols);
}

fn entry<'a>(report: &'a Value, source_id: &str) -> &'a Value {
    report["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["source_id"] == source_id)
        .unwrap_or_else(|| panic!("no entry for {source_id}: {report:#}"))
}

fn has_note(e: &Value, needle: &str) -> bool {
    e["notes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|n| n.as_str().unwrap().contains(needle))
}

/// imported_from source id → (agent-swarm id, parent id, title).
fn imported_rows(env: &Env) -> HashMap<String, (String, Option<String>, String)> {
    let c = Connection::open_with_flags(env.db_path(), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let mut st = c
        .prepare("SELECT imported_from, id, parent_id, title FROM sessions WHERE imported_from IS NOT NULL")
        .unwrap();
    st.query_map([], |r| {
        let src: String = r.get(0)?;
        Ok((
            src.strip_prefix("agent-deck:").unwrap_or(&src).to_string(),
            (r.get(1)?, r.get(2)?, r.get(3)?),
        ))
    })
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

#[test]
fn importer_tolerates_missing_optional_columns_and_tables() {
    let env = Env::new();
    let a = env.dir("a");
    // only the three required columns, no other table
    let minimal = env.path("deck/minimal.db");
    {
        let c = deck_db(
            &minimal,
            "delete",
            "CREATE TABLE instances (id TEXT PRIMARY KEY, title TEXT, project_path TEXT);",
        );
        deck_instance_cols(
            &c,
            &[
                ("id", tv("m1")),
                ("title", tv("min")),
                ("project_path", tv(&a.to_string_lossy())),
            ],
        );
    }
    let r = env.import_json(&minimal, &["--dry-run"]);
    assert_eq!(r["summary"]["imported"], 1, "{r:#}");
    assert_eq!(r["source_schema"], Value::Null);
    let e = entry(&r, "m1");
    assert_eq!(e["source_tool"], "shell");
    assert_eq!(e["group"], Value::Null);
    assert!(r["groups_created"].as_array().unwrap().is_empty());

    // groups without display names / order; extra unknown columns and
    // tables; metadata without a schema_version row
    let drift = env.path("deck/drift.db");
    {
        let c = deck_db(
            &drift,
            "wal",
            "CREATE TABLE instances (id TEXT PRIMARY KEY, title TEXT, project_path TEXT, group_path TEXT,
                 tool TEXT, brand_new_column BLOB, created_at INTEGER);
             CREATE TABLE groups (path TEXT PRIMARY KEY, colour TEXT);
             CREATE TABLE metadata (key TEXT PRIMARY KEY, value TEXT);
             CREATE TABLE future_feature (x);
             INSERT INTO metadata VALUES ('something_else', '1');",
        );
        deck_instance(
            &c,
            "d1",
            "drifted",
            &a,
            &[
                ("group_path", tv("team/sub")),
                ("tool", tv("shell")),
                ("brand_new_column", Sql::Blob(vec![1, 2])),
            ],
        );
        put(&c, "groups", &[("path", tv("team")), ("colour", tv("red"))]);
    }
    let r = env.import_json(&drift, &[]);
    assert_eq!(r["summary"]["imported"], 1, "{r:#}");
    assert_eq!(r["source_schema"], Value::Null);
    assert_eq!(entry(&r, "d1")["group"], "team/sub");
    assert_eq!(env.show("drifted")["group"], "team/sub");

    // what cannot work is a clear error naming the file
    let cases = [
        (
            "no-title.db",
            "CREATE TABLE instances (id TEXT, project_path TEXT);",
            "`title`",
        ),
        (
            "no-id.db",
            "CREATE TABLE instances (title TEXT, project_path TEXT);",
            "`id`",
        ),
        (
            "no-instances.db",
            "CREATE TABLE sessions (id TEXT);",
            "no `instances` table",
        ),
        ("empty.db", "", "no `instances` table"),
    ];
    for (name, schema, needle) in cases {
        let p = env.path(&format!("deck/{name}"));
        drop(deck_db(&p, "delete", schema));
        let o = env.import_out(&p, &[]);
        assert_eq!(o.code(), Some(1), "{name}");
        assert!(
            o.se().contains(needle) && o.se().contains(&p.display().to_string()),
            "{name}: {}",
            o.se()
        );
    }
    let text = env.path("deck/text.db");
    std::fs::write(&text, "not sqlite at all").unwrap();
    let o = env.import_out(&text, &[]);
    assert_eq!(o.code(), Some(1));
    assert!(o.se().contains(&text.display().to_string()), "{}", o.se());
    // nothing was imported by the failed attempts
    assert_eq!(
        env.json(&["list", "--no-refresh"])
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

fn deck_instance_cols(c: &Connection, cols: &[(&str, Sql)]) {
    put(c, "instances", cols);
}

#[test]
fn drifted_optional_tables_do_not_abort_the_import() {
    let env = Env::new();
    let a = env.dir("a");
    for (name, extra_schema) in [
        (
            "links.db",
            "CREATE TABLE session_links (session_id TEXT, harness TEXT, native_id TEXT);",
        ),
        ("meta.db", "CREATE TABLE metadata (name TEXT, val TEXT);"),
    ] {
        let p = env.path(&format!("deck/{name}"));
        {
            let c = deck_db(
                &p,
                "delete",
                &format!(
                    "CREATE TABLE instances (id TEXT PRIMARY KEY, title TEXT, project_path TEXT);{extra_schema}"
                ),
            );
            deck_instance_cols(
                &c,
                &[
                    ("id", tv(name)),
                    ("title", tv(name)),
                    ("project_path", tv(&a.to_string_lossy())),
                ],
            );
        }
        let o = env.import_out(&p, &["--dry-run"]);
        assert!(o.status.success(), "{name}: {}", o.se());
    }
}

#[test]
fn importer_survives_nulls_and_absurd_values() {
    let env = Env::new();
    let deck = env.path("deck/loose.db");
    let home_dir = env.home().join("deckhome");
    std::fs::create_dir_all(&home_dir).unwrap();
    let a_file = env.work.join("a-file");
    std::fs::write(&a_file, "x").unwrap();
    let mut keys: Vec<&str> = Vec::new();
    {
        let c = deck_db(&deck, "delete", LOOSE_DECK_SCHEMA);
        let mut row = |key: &'static str, cols: Vec<(&'static str, Sql)>| {
            let dir = env.dir(key);
            let mut all: Vec<(&str, Sql)> = vec![
                ("id", tv(key)),
                ("project_path", tv(&dir.to_string_lossy())),
            ];
            for (k, v) in cols {
                match all.iter_mut().find(|c| c.0 == k) {
                    Some(slot) => slot.1 = v,
                    None => all.push((k, v)),
                }
            }
            put(&c, "instances", &all);
            keys.push(key);
        };
        row("all-null", vec![]);
        row(
            "huge-created",
            vec![("title", tv("huge")), ("created_at", iv(i64::MAX))],
        );
        row(
            "neg-created",
            vec![("title", tv("neg")), ("created_at", iv(-5))],
        );
        row(
            "real-created",
            vec![("title", tv("real")), ("created_at", Sql::Real(1e300))],
        );
        row(
            "nan-created",
            vec![("title", tv("nan")), ("created_at", Sql::Real(f64::NAN))],
        );
        row(
            "text-created",
            vec![("title", tv("text")), ("created_at", tv("yesterday"))],
        );
        row(
            "ms-created",
            vec![("title", tv("ms")), ("created_at", iv(1_700_000_000_123))],
        );
        row("long-title", vec![("title", tv(&"x".repeat(10_000)))]);
        row(
            "ctrl-title",
            vec![("title", tv("a\u{1b}[31mb\u{7}c\td\ne"))],
        );
        row("only-ctrl", vec![("title", tv("\n\t\u{1}"))]);
        row(
            "blob-title",
            vec![("title", Sql::Blob(vec![b'f', 0xff, b'o']))],
        );
        row(
            "conductor-text",
            vec![("title", tv("cond-text")), ("is_conductor", tv("yes"))],
        );
        row(
            "conductor-two",
            vec![("title", tv("cond-two")), ("is_conductor", iv(2))],
        );
        row(
            "tool-spaces",
            vec![("title", tv("spaced")), ("tool", tv(" claude "))],
        );
        row(
            "tool-upper",
            vec![("title", tv("upper")), ("tool", tv("CLAUDE"))],
        );
        row(
            "tilde-path",
            vec![("title", tv("tilde")), ("project_path", tv("~/deckhome"))],
        );
        row(
            "file-path",
            vec![
                ("title", tv("file")),
                ("project_path", tv(&a_file.to_string_lossy())),
            ],
        );
        row(
            "bad-tool-data",
            vec![
                ("title", tv("btd")),
                ("tool", tv("claude")),
                (
                    "tool_data",
                    tv(r#"{"claude_session_id": 5, "last_activity_at": "soon"}"#),
                ),
            ],
        );
        row(
            "float-activity",
            vec![
                ("title", tv("fa")),
                ("tool_data", tv(r#"{"last_activity_at": 1e20}"#)),
            ],
        );
        row(
            "garbage-tool-data",
            vec![
                ("title", tv("gtd")),
                ("tool", tv("claude")),
                ("tool_data", tv("{{{")),
            ],
        );
        row(
            "arch-neg",
            vec![("title", tv("arch-neg")), ("archived_at", iv(-1))],
        );
        row(
            "arch-text",
            vec![("title", tv("arch-text")), ("archived_at", tv("x"))],
        );
        row(
            "self-parent",
            vec![
                ("title", tv("self")),
                ("parent_session_id", tv("self-parent")),
            ],
        );
        row(
            "group-slash",
            vec![("title", tv("gslash")), ("group_path", tv("/"))],
        );
        row(
            "group-long",
            vec![("title", tv("glong")), ("group_path", tv(&"g".repeat(150)))],
        );
        row(
            "sort-text",
            vec![("title", tv("sort")), ("sort_order", tv("abc"))],
        );
        row(
            "weird-ints",
            vec![
                ("title", tv("ints")),
                ("last_accessed", iv(i64::MIN)),
                ("sort_order", iv(i64::MAX)),
            ],
        );
    }
    let t0 = now_ms();
    let r = env.import_json(&deck, &[]);
    let t1 = now_ms();
    let skipped: BTreeSet<&str> = ["tool-upper", "file-path"].into_iter().collect();
    for key in &keys {
        let e = entry(&r, key);
        let want = if skipped.contains(key) {
            "skipped"
        } else {
            "imported"
        };
        assert_eq!(e["action"], want, "{key}: {e:#}");
    }
    assert!(
        entry(&r, "tool-upper")["reason"]
            .as_str()
            .unwrap()
            .contains("'CLAUDE'")
    );
    assert!(
        entry(&r, "file-path")["reason"]
            .as_str()
            .unwrap()
            .contains("does not exist")
    );
    let title = |k: &str| entry(&r, k)["title"].as_str().unwrap().to_string();
    assert_eq!(title("all-null"), "all-null", "no title: directory name");
    assert_eq!(title("only-ctrl"), "only-ctrl");
    assert_eq!(title("long-title"), "x".repeat(190));
    assert_eq!(title("ctrl-title"), "a [31mb c d e");
    assert_eq!(title("blob-title"), "f\u{fffd}o");
    assert_eq!(entry(&r, "tool-spaces")["source_tool"], " claude ");
    assert!(has_note(entry(&r, "conductor-two"), "conductor"));
    assert!(!has_note(entry(&r, "conductor-text"), "conductor"));
    assert!(has_note(
        entry(&r, "bad-tool-data"),
        "no Claude conversation id"
    ));
    assert!(has_note(entry(&r, "group-slash"), "group name not usable"));
    assert!(has_note(entry(&r, "group-long"), "group name not usable"));
    assert!(!has_note(entry(&r, "self-parent"), "not imported"));
    assert_eq!(entry(&r, "self-parent")["parent_session_id"], Value::Null);

    // stored values are sane
    let list = env.json(&["list", "--no-refresh", "--all"]);
    let rows = list.as_array().unwrap();
    assert_eq!(rows.len(), keys.len() - skipped.len());
    let by = |t: &str| rows.iter().find(|s| s["title"] == t).unwrap().clone();
    assert_eq!(by("huge")["created_at"], i64::MAX);
    assert_eq!(by("real")["created_at"], i64::MAX);
    assert_eq!(by("ms")["created_at"], 1_700_000_000_123i64);
    for t in ["neg", "text", "nan", "all-null"] {
        let c = by(t)["created_at"].as_i64().unwrap();
        assert!((t0..=t1).contains(&c), "{t}: created_at {c} not 'now'");
    }
    for t in ["arch-neg", "arch-text"] {
        assert_eq!(by(t)["archived_at"], Value::Null, "{t}");
    }
    assert_eq!(by("spaced")["tool"], "claude");
    assert_eq!(
        by("tilde")["path"],
        home_dir.canonicalize().unwrap().to_string_lossy().as_ref()
    );
    assert_eq!(by("glong")["group"], Value::Null);
    // every imported title is a valid agent-swarm title and a usable handle
    for s in rows {
        let t = s["title"].as_str().unwrap();
        assert!(!t.trim().is_empty() && t.chars().count() <= 200, "{t:?}");
        assert!(!t.chars().any(char::is_control), "{t:?}");
        assert_eq!(env.show(t)["id"], s["id"]);
    }
    // re-running changes nothing
    let again = env.import_json(&deck, &[]);
    assert_eq!(again["summary"]["imported"], 0, "{again:#}");
    assert_eq!(again["summary"]["unchanged"], keys.len() - skipped.len());
    assert_eq!(
        env.json(&["list", "--no-refresh", "--all"])
            .as_array()
            .unwrap()
            .len(),
        rows.len()
    );
}

#[test]
fn rows_with_null_or_duplicate_ids_do_not_abort_the_import() {
    let env = Env::new();
    let deck = env.path("deck/dups.db");
    {
        let c = deck_db(
            &deck,
            "delete",
            "CREATE TABLE instances (id TEXT, title TEXT, project_path TEXT);",
        );
        for (id, title, dir) in [
            (Sql::Null, "null-a", "na"),
            (Sql::Null, "null-b", "nb"),
            (tv("same"), "dup-a", "da"),
            (tv("same"), "dup-b", "db"),
            (tv("fine-1"), "fine-1", "f1"),
            (tv("fine-2"), "fine-2", "f2"),
        ] {
            let d = env.dir(dir);
            deck_instance_cols(
                &c,
                &[
                    ("id", id),
                    ("title", tv(title)),
                    ("project_path", tv(&d.to_string_lossy())),
                ],
            );
        }
    }
    let o = env.import_out(&deck, &[]);
    assert!(o.status.success(), "{}", o.se());
    let r: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(entry(&r, "fine-1")["action"], "imported");
    assert_eq!(entry(&r, "fine-2")["action"], "imported");
}

#[test]
fn a_thousand_row_agent_deck_imports_quickly_and_idempotently() {
    const N: usize = 1000;
    let env = Env::new();
    let deck = env.path("deck/big.db");
    let dirs: Vec<PathBuf> = (0..10).map(|i| env.dir(&format!("d{i}"))).collect();
    let missing = env.work.join("missing-dir");
    let projects = env.home().join(".claude/projects/-p");
    std::fs::create_dir_all(&projects).unwrap();
    let id = |i: usize| format!("{:04x}{i:04x}-0000-4000-8000-{i:012}", i % 7);
    let mut expect_skipped = 0usize;
    let mut skipped_ids = HashSet::new();
    {
        let c = deck_db(&deck, "wal", DECK_SCHEMA);
        c.execute_batch("BEGIN").unwrap();
        for g in 0..20i64 {
            put(
                &c,
                "groups",
                &[
                    ("path", tv(&format!("g{g}"))),
                    ("name", tv(&format!("Group {g}"))),
                    ("expanded", iv(g % 2)),
                    ("sort_order", iv(g)),
                ],
            );
            put(
                &c,
                "groups",
                &[
                    ("path", tv(&format!("g{g}/sub"))),
                    ("name", tv("Sub")),
                    ("expanded", iv(1)),
                    ("sort_order", iv(100 + g)),
                ],
            );
        }
        for i in 0..N {
            let archived = i % 20 == 19;
            let tool = if i % 50 == 49 {
                "gemini"
            } else if i % 2 == 0 {
                "claude"
            } else {
                "shell"
            };
            let gone = i % 33 == 32;
            let path = if gone {
                missing.clone()
            } else {
                dirs[i % 10].clone()
            };
            let title = if i % 100 == 0 {
                String::new()
            } else {
                format!("t{}", i % 25)
            };
            let group = match i % 3 {
                0 => format!("g{}", i % 20),
                1 => format!("g{}/sub", i % 20),
                _ => String::new(),
            };
            let parent = if i > 0 && i % 4 == 0 {
                id(i / 2)
            } else {
                String::new()
            };
            let conv = format!("{i:08x}-1111-4222-8333-{i:012x}");
            let tool_data = if tool == "claude" {
                if i % 3 == 0 {
                    std::fs::write(projects.join(format!("{conv}.jsonl")), "{}\n").unwrap();
                }
                json!({"claude_session_id": conv, "last_activity_at": 1_700_000_500 + i})
                    .to_string()
            } else {
                "{}".to_string()
            };
            deck_instance(
                &c,
                &id(i),
                &title,
                &path,
                &[
                    ("group_path", tv(&group)),
                    ("tool", tv(tool)),
                    ("parent_session_id", tv(&parent)),
                    ("archived_at", iv(if archived { 1_700_000_900 } else { 0 })),
                    ("tool_data", tv(&tool_data)),
                    ("created_at", iv(1_700_000_000 + i as i64)),
                    ("sort_order", iv((i % 13) as i64)),
                ],
            );
            if archived || tool == "gemini" || gone {
                expect_skipped += 1;
                skipped_ids.insert(id(i));
            }
        }
        c.execute_batch("COMMIT").unwrap();
    }
    let expect_imported = N - expect_skipped;

    let t = Instant::now();
    let dry = env.import_json(&deck, &["--dry-run"]);
    let t_dry = t.elapsed();
    let t = Instant::now();
    let real = env.import_json(&deck, &[]);
    let t_real = t.elapsed();
    let t = Instant::now();
    let again = env.import_json(&deck, &[]);
    let t_again = t.elapsed();
    eprintln!(
        "1000-row agent-deck import (debug build): dry run {t_dry:?}, import {t_real:?}, re-run {t_again:?}"
    );
    for r in [&dry, &real] {
        assert_eq!(r["summary"]["total"], N);
        assert_eq!(
            r["summary"]["imported"], expect_imported,
            "{:#}",
            r["summary"]
        );
        assert_eq!(r["summary"]["skipped"], expect_skipped);
    }
    assert_eq!(again["summary"]["imported"], 0);
    assert_eq!(again["summary"]["unchanged"], expect_imported);
    assert!(t_real < Duration::from_secs(60), "import took {t_real:?}");

    let rows = imported_rows(&env);
    assert_eq!(rows.len(), expect_imported);
    // titles are unique within each group, and agent-deck's titles are
    // kept across groups (25 titles over 41 groups)
    let all = env.db().list_sessions(true).unwrap();
    assert_eq!(all.len(), rows.len());
    let pairs: HashSet<(Option<&str>, &str)> = all
        .iter()
        .map(|s| (s.group.as_deref(), s.title.as_str()))
        .collect();
    assert_eq!(pairs.len(), all.len(), "duplicate titles within a group");
    let plain_t1 = all.iter().filter(|s| s.title == "t1").count();
    assert!(plain_t1 > 1, "'t1' kept in {plain_t1} groups");
    for i in (4..N).step_by(4) {
        let (child, parent) = (id(i), id(i / 2));
        let Some((_, parent_id, _)) = rows.get(&child) else {
            continue;
        };
        match rows.get(&parent) {
            Some((pid, _, _)) => assert_eq!(parent_id.as_deref(), Some(pid.as_str()), "{child}"),
            None => {
                assert!(skipped_ids.contains(&parent));
                assert_eq!(parent_id, &None, "{child}");
            }
        }
    }
    // dry run and real run planned the same titles
    for e in dry["entries"].as_array().unwrap() {
        let src = e["source_id"].as_str().unwrap();
        assert_eq!(e["title"], entry(&real, src)["title"], "{src}");
    }
}

/// The collision fixture: 40 "shell"s whose ids share their first 8
/// alphanumerics, a source title that looks like a generated one, and two
/// long titles equal in their first 190 characters.
fn collision_deck(env: &Env) -> PathBuf {
    let deck = env.path("deck/collide.db");
    let d = env.dir("c");
    let c = deck_db(&deck, "delete", DECK_SCHEMA);
    for i in 0..40i64 {
        deck_instance(
            &c,
            &format!("abcdabcd-{i:04}-4000-8000-000000000000"),
            "shell",
            &d,
            &[("created_at", iv(1_700_000_000 + i))],
        );
    }
    deck_instance(
        &c,
        "zz000003",
        "shell-3",
        &d,
        &[("created_at", iv(1_700_000_100))],
    );
    let long = "L".repeat(190);
    deck_instance(
        &c,
        "longa000",
        &format!("{long}-a"),
        &d,
        &[("created_at", iv(1_700_000_200))],
    );
    deck_instance(
        &c,
        "longb000",
        &format!("{long}-b"),
        &d,
        &[("created_at", iv(1_700_000_201))],
    );
    deck
}

fn titles_by_source(r: &Value) -> BTreeMap<String, String> {
    r["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| {
            (
                e["source_id"].as_str().unwrap().to_string(),
                e["title"].as_str().unwrap_or("").to_string(),
            )
        })
        .collect()
}

#[test]
fn long_title_collision_chains_resolve_deterministically() {
    let run_once = || -> (Env, Value) {
        let env = Env::new();
        // in the group the agent-deck sessions land in (my-sessions)
        for t in ["shell", "shell-2", "shell-abcd"] {
            env.add(t, &["-g", "my-sessions"]);
        }
        let deck = collision_deck(&env);
        let r = env.import_json(&deck, &[]);
        (env, r)
    };
    let (env, r) = run_once();
    let (_env_b, r_b) = run_once();
    let map = titles_by_source(&r);
    assert_eq!(map, titles_by_source(&r_b), "titles are not deterministic");
    let sid = |i: i64| format!("abcdabcd-{i:04}-4000-8000-000000000000");
    // oldest first: the 4- and 8-character tags, then the numbers
    assert_eq!(map[&sid(0)], "shell-abcdabcd");
    assert_eq!(map[&sid(1)], "shell-3");
    for i in 2..40 {
        assert_eq!(map[&sid(i)], format!("shell-{}", i + 2), "{i}");
    }
    assert_eq!(map["zz000003"], "shell-3-zz00");
    let long = "L".repeat(190);
    assert_eq!(map["longa000"], long);
    assert_eq!(map["longb000"], format!("{long}-long"));
    let all: Vec<&String> = map.values().collect();
    let unique: HashSet<&&String> = all.iter().collect();
    assert_eq!(unique.len(), all.len());
    assert!(all.iter().all(|t| t.chars().count() <= 200));
    assert!(has_note(entry(&r, "zz000003"), "is taken"));

    // stable across runs, and a user's rename is respected
    env.ok(&["rename", "shell-5", "renamed-by-user"]);
    let again = env.import_json(&collision_deck_path(&env), &[]);
    assert_eq!(again["summary"]["imported"], 0);
    // "shell" is the user's own session: the suffixed ones are not renamed
    assert_eq!(again["summary"]["renamed"], 0);
    assert!(has_note(entry(&again, &sid(0)), "is taken in its group"));
    assert_eq!(entry(&again, &sid(3))["title"], "renamed-by-user");
    let mut want = map.clone();
    want.insert(sid(3), "renamed-by-user".into());
    assert_eq!(titles_by_source(&again), want);
}

fn collision_deck_path(env: &Env) -> PathBuf {
    env.path("deck/collide.db")
}

#[test]
fn cyclic_self_and_missing_parents_import_without_hanging() {
    let env = Env::new();
    let deck = env.path("deck/cycles.db");
    {
        let c = deck_db(&deck, "delete", DECK_SCHEMA);
        for (id, parent, archived) in [
            ("A", "B", 0),
            ("B", "A", 0),
            ("C", "C", 0),
            ("D", "E", 0),
            ("E", "F", 0),
            ("F", "D", 0),
            ("G", "ghost", 0),
            ("I", "", 1_700_000_100),
            ("H", "I", 0),
        ] {
            let d = env.dir(id);
            deck_instance(
                &c,
                id,
                &format!("node-{id}"),
                &d,
                &[
                    ("parent_session_id", tv(parent)),
                    ("archived_at", iv(archived)),
                ],
            );
        }
    }
    let r = env.import_json(&deck, &[]);
    assert_eq!(r["summary"]["imported"], 8, "{r:#}");
    let rows = imported_rows(&env);
    let id_of = |k: &str| rows[k].0.clone();
    let parent_of = |k: &str| rows[k].1.clone();
    // cycles are kept exactly as agent-deck had them
    assert_eq!(parent_of("A"), Some(id_of("B")));
    assert_eq!(parent_of("B"), Some(id_of("A")));
    assert_eq!(parent_of("D"), Some(id_of("E")));
    assert_eq!(parent_of("E"), Some(id_of("F")));
    assert_eq!(parent_of("F"), Some(id_of("D")));
    // a self-parent is no parent, silently
    assert_eq!(parent_of("C"), None);
    assert!(!has_note(entry(&r, "C"), "parent"));
    // missing and skipped parents: no parent, with a note
    assert_eq!(parent_of("G"), None);
    assert!(has_note(entry(&r, "G"), "parent ghost is not imported"));
    assert_eq!(parent_of("H"), None);
    assert!(has_note(entry(&r, "H"), "parent I is not imported"));
    // everything that walks parent links terminates
    assert_eq!(env.json(&["list"]).as_array().unwrap().len(), 8);
    let kids = env.json(&["session", "children", "node-A"]);
    assert_eq!(kids.as_array().unwrap().len(), 1);
    assert_eq!(kids[0]["title"], "node-B");
    // a hook on a node of a cycle posts exactly one hop
    env.hook_json(
        "Stop",
        &id_of("A"),
        &json!({"last_assistant_message": "NEED: loop check"}),
    )
    .assert_silent_success("hook");
    let db = env.db();
    assert_eq!(db.peek_inbox(&id_of("B")).unwrap().len(), 1);
    assert!(db.peek_inbox(&id_of("A")).unwrap().is_empty());
    // the archived parent arrives later; nothing loops or duplicates
    let r2 = env.import_json(&deck, &["--include-archived"]);
    assert_eq!(r2["summary"]["imported"], 1);
    assert_eq!(env.json(&["list", "--all"]).as_array().unwrap().len(), 9);
}

#[test]
fn a_wal_source_with_a_concurrent_writer_is_imported_as_one_consistent_snapshot() {
    let env = Env::new();
    let a = env.dir("a");
    let deck = env.path("deck/profiles/default/state.db");
    let c = deck_db(&deck, "wal", DECK_SCHEMA);
    deck_instance(&c, "static", "static", &a, &[]);
    let stop = Arc::new(AtomicBool::new(false));
    let writer = {
        let (stop, a) = (stop.clone(), a.clone());
        std::thread::spawn(move || {
            c.busy_timeout(Duration::from_secs(10)).unwrap();
            let mut k: i64 = 0;
            while !stop.load(Ordering::SeqCst) && k < 3000 {
                // a group, a parent and its child appear in one transaction
                c.execute_batch("BEGIN IMMEDIATE").unwrap();
                put(
                    &c,
                    "groups",
                    &[
                        ("path", tv(&format!("grp{k}"))),
                        ("name", tv(&format!("Group K {k}"))),
                    ],
                );
                deck_instance(
                    &c,
                    &format!("p-{k}"),
                    &format!("p{k}"),
                    &a,
                    &[
                        ("created_at", iv(1_700_000_000 + k)),
                        ("group_path", tv("")),
                    ],
                );
                deck_instance(
                    &c,
                    &format!("c-{k}"),
                    &format!("c{k}"),
                    &a,
                    &[
                        ("created_at", iv(1_700_000_000 + k)),
                        ("parent_session_id", tv(&format!("p-{k}"))),
                        ("group_path", tv(&format!("grp{k}"))),
                    ],
                );
                c.execute(
                    "UPDATE instances SET tool_data = ?1 WHERE id = 'static'",
                    [json!({"k": k}).to_string()],
                )
                .unwrap();
                c.execute_batch("COMMIT").unwrap();
                if k % 25 == 0 {
                    let _: rusqlite::Result<(i64, i64, i64)> =
                        c.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |r| {
                            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                        });
                }
                k += 1;
                std::thread::sleep(Duration::from_millis(1));
            }
            k
        })
    };
    let check = |r: &Value| {
        for e in r["entries"].as_array().unwrap() {
            let src = e["source_id"].as_str().unwrap();
            if let Some(k) = src.strip_prefix("c-") {
                if e["action"] == "imported" {
                    assert_ne!(e["parent_session_id"], Value::Null, "{e:#}");
                    assert_eq!(e["group"], format!("Group K {k}"), "{e:#}");
                }
            }
        }
    };
    let deck_dir = env.path("deck");
    for _ in 0..5 {
        let r = env.import_json(&deck_dir, &[]);
        check(&r);
    }
    stop.store(true, Ordering::SeqCst);
    let written = writer.join().unwrap();
    assert!(written > 0, "the writer never ran");
    let r = env.import_json(&deck_dir, &[]);
    check(&r);
    let rows = imported_rows(&env);
    assert_eq!(
        rows.len() as i64,
        1 + 2 * written,
        "rows lost or duplicated"
    );
    for k in 0..written {
        let (_, parent, _) = &rows[&format!("c-{k}")];
        assert_eq!(
            parent.as_deref(),
            Some(rows[&format!("p-{k}")].0.as_str()),
            "c-{k}"
        );
    }
}

#[test]
fn a_rollback_journal_source_is_byte_identical_afterwards_even_when_read_only() {
    let env = Env::new();
    let deck_dir = env.path("deck");
    let deck = deck_dir.join("state.db");
    {
        let c = deck_db(&deck, "delete", DECK_SCHEMA);
        for i in 0..20 {
            let d = env.dir(&format!("s{i}"));
            deck_instance(
                &c,
                &format!("src-{i}"),
                &format!("s{}", i % 4),
                &d,
                &[("tool", tv(if i % 2 == 0 { "claude" } else { "shell" }))],
            );
        }
        put(
            &c,
            "groups",
            &[("path", tv("my-sessions")), ("name", tv("Mine"))],
        );
        put(
            &c,
            "metadata",
            &[("key", tv("schema_version")), ("value", tv("13"))],
        );
    }
    std::fs::write(
        deck_dir.join("config.toml"),
        "[profiles.work.claude]\nconfig_dir = \"~/.cw\"\n",
    )
    .unwrap();
    let before = snapshot(&deck_dir, false);
    let cfg = deck_dir.join("config.toml").to_string_lossy().into_owned();
    let deck_s = deck.to_string_lossy().into_owned();
    env.import_json(&deck, &["--dry-run"]);
    env.import_json(&deck, &[]);
    env.import_json(&deck, &["--include-archived"]);
    env.ok(&[
        "import",
        "agent-deck",
        "--from",
        &deck_s,
        "--deck-config",
        &cfg,
        "--accounts-only",
    ]);
    assert_eq!(
        snapshot(&deck_dir, false),
        before,
        "the source was modified or gained files"
    );

    // a read-only file in a read-only directory can be imported
    if perms_apply() {
        let env2 = Env::new();
        std::fs::set_permissions(&deck, std::fs::Permissions::from_mode(0o444)).unwrap();
        std::fs::set_permissions(&deck_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let o = env2.import_out(&deck, &[]);
        std::fs::set_permissions(&deck_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&deck, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(o.status.success(), "{}", o.se());
        let r: Value = serde_json::from_slice(&o.stdout).unwrap();
        assert_eq!(r["summary"]["imported"], 20, "{r:#}");
        assert_eq!(snapshot(&deck_dir, false), before);
    }
}

#[test]
fn a_cleanly_closed_wal_source_gains_no_files() {
    let env = Env::new();
    let deck_dir = env.path("deck");
    let deck = deck_dir.join("state.db");
    {
        let c = deck_db(&deck, "wal", DECK_SCHEMA);
        deck_instance(&c, "w1", "w", &env.dir("w"), &[]);
    }
    let before = snapshot(&deck_dir, false);
    assert_eq!(before.len(), 1, "{:?}", before.keys());
    env.import_json(&deck, &["--dry-run"]);
    let after = snapshot(&deck_dir, false);
    assert_eq!(
        after.keys().collect::<Vec<_>>(),
        before.keys().collect::<Vec<_>>(),
        "files appeared next to the source"
    );
    assert!(after == before, "the source file changed");
}

#[test]
fn concurrent_imports_and_conflicting_adds_never_duplicate_anything() {
    let env = Env::new();
    let deck = env.path("deck/state.db");
    {
        let c = deck_db(&deck, "wal", DECK_SCHEMA);
        for i in 0..30i64 {
            let d = env.dir(&format!("i{}", i % 5));
            deck_instance(
                &c,
                &format!("src-{i:02}"),
                &format!("t{}", i % 6),
                &d,
                &[("created_at", iv(1_700_000_000 + i))],
            );
        }
    }
    env.ok(&["status"]);
    let work = env.work.to_string_lossy().into_owned();
    let deck_s = deck.to_string_lossy().into_owned();
    let mut running = Vec::new();
    for i in 0..8 {
        let mut c = env.cmd();
        c.args(["--json", "import", "agent-deck", "--from", &deck_s]);
        running.push(("import", spawn(c, None)));
        // into the group the imported sessions land in: titles are unique
        // per group, so that is where they compete
        let mut c = env.cmd();
        c.args([
            "add",
            &work,
            "-g",
            "my-sessions",
            "-t",
            &format!("t{}", i % 6),
        ]);
        running.push(("add", spawn(c, None)));
    }
    for (kind, r) in running {
        let o = r.finish(CMD_TIMEOUT);
        if kind == "import" {
            assert!(o.status.success(), "import: {}", o.se());
        } else if !o.status.success() {
            assert_eq!(o.code(), Some(1));
            assert!(o.se().contains("already exists"), "{}", o.se());
        }
    }
    let rows = imported_rows(&env);
    assert_eq!(
        rows.len(),
        30,
        "a source row was imported twice or not at all"
    );
    let all = env.db().list_sessions(true).unwrap();
    assert!(
        all.iter()
            .all(|s| s.group.as_deref() == Some("my-sessions"))
    );
    let titles: HashSet<&str> = all.iter().map(|s| s.title.as_str()).collect();
    assert_eq!(titles.len(), all.len(), "duplicate titles");
    let again = env.import_json(&deck, &[]);
    assert_eq!(again["summary"]["unchanged"], 30);
}

#[test]
fn dry_run_writes_nothing_and_plans_exactly_what_the_real_run_does() {
    let env = Env::with_config("[accounts.work]\nclaude_config_dir = \"~/.claude-work\"\n");
    let deck = env.path("deck/state.db");
    let conv = |i: u32| format!("{i:08x}-aaaa-4aaa-8aaa-{i:012x}");
    let c = deck_db(&deck, "wal", DECK_SCHEMA);
    put(
        &c,
        "groups",
        &[
            ("path", tv("team")),
            ("name", tv("Team")),
            ("expanded", iv(0)),
            ("sort_order", iv(1)),
        ],
    );
    for i in 0..5u32 {
        let d = env.dir(&format!("r{i}"));
        deck_instance(
            &c,
            &format!("r{i}"),
            "dup",
            &d,
            &[
                ("tool", tv("claude")),
                ("account", tv(if i % 2 == 0 { "work" } else { "" })),
                ("group_path", tv("team")),
                (
                    "tool_data",
                    tv(&json!({"claude_session_id": conv(i)}).to_string()),
                ),
                ("created_at", iv(1_700_000_000 + i64::from(i))),
            ],
        );
    }
    // existing state: a manual session using the title, and a first import
    env.add("dup", &[]);
    env.import_json(&deck, &[]);
    // agent-deck moves on: new rows, a new conversation, a transcript appears
    for i in 5..9u32 {
        let d = env.dir(&format!("r{i}"));
        deck_instance(
            &c,
            &format!("r{i}"),
            "dup",
            &d,
            &[
                ("parent_session_id", tv("r1")),
                ("group_path", tv("team")),
                ("created_at", iv(1_700_000_000 + i64::from(i))),
            ],
        );
    }
    c.execute(
        "UPDATE instances SET tool_data = ?1 WHERE id = 'r1'",
        [json!({"claude_session_id": conv(77)}).to_string()],
    )
    .unwrap();
    let projects = env.home().join(".claude-work/projects/-x");
    std::fs::create_dir_all(&projects).unwrap();
    std::fs::write(projects.join(format!("{}.jsonl", conv(0))), "{}\n").unwrap();
    drop(c);

    let snap = || {
        (
            store_files(&env.data_dir()),
            snapshot(&env.config_dir(), false),
            snapshot(&env.cache_dir(), false),
            std::fs::read(env.db_path()).unwrap(),
        )
    };
    let before = snap();
    let dry = env.import_json(&deck, &["--dry-run"]);
    assert_eq!(dry["dry_run"], true);
    assert_eq!(snap(), before, "a dry run wrote something");
    let real = env.import_json(&deck, &[]);
    assert_eq!(real["dry_run"], false);

    let norm = |r: &Value| -> Value {
        let mut r = r.clone();
        r.as_object_mut().unwrap().remove("dry_run");
        for e in r["entries"].as_array_mut().unwrap() {
            if e["action"] == "imported" {
                let o = e.as_object_mut().unwrap();
                o.remove("session_id");
                o.remove("parent_session_id");
            }
        }
        r
    };
    assert_eq!(norm(&dry), norm(&real));
    assert_eq!(real["summary"]["imported"], 4, "{real:#}");
    assert_eq!(
        entry(&real, "r0")["action"],
        "updated",
        "transcript appeared: now resumable"
    );
    assert_eq!(entry(&real, "r1")["action"], "updated", "new conversation");
    for i in 5..9 {
        assert_ne!(
            entry(&real, &format!("r{i}"))["parent_session_id"],
            Value::Null
        );
    }
}

#[test]
fn dry_run_against_older_stores_never_migrates_them() {
    let env = Env::new();
    let deck = env.path("deck/state.db");
    {
        let c = deck_db(&deck, "delete", DECK_SCHEMA);
        deck_instance(&c, "old-import", "was-imported", &env.dir("o"), &[]);
        deck_instance(&c, "new-one", "fresh", &env.dir("n"), &[]);
    }
    std::fs::create_dir_all(env.data_dir()).unwrap();
    {
        let c = v2_store(&env.db_path());
        v1_insert(
            &c,
            &v1_row(
                "11111111-0000-4000-8000-00000000000a",
                "was-imported",
                "stopped",
                0,
            ),
        );
        c.execute(
            "UPDATE sessions SET imported_from = 'agent-deck:old-import', path = ?1",
            [env.work.join("o").to_string_lossy()],
        )
        .unwrap();
    }
    let before = dump(&env.db_path());
    let r = env.import_json(&deck, &["--dry-run"]);
    assert_eq!(entry(&r, "old-import")["action"], "unchanged", "{r:#}");
    assert_eq!(entry(&r, "new-one")["action"], "imported");
    assert_eq!(
        dump(&env.db_path()),
        before,
        "the v2 store was changed by a dry run"
    );
    // the real run migrates and imports
    let r = env.import_json(&deck, &[]);
    assert_eq!(r["summary"]["imported"], 1);
    assert_eq!(env.db().schema_version().unwrap(), SCHEMA_VERSION);
}

#[test]
fn include_archived_imports_archived_rows_as_archived() {
    let env = Env::new();
    let deck = env.path("deck/state.db");
    {
        let c = deck_db(&deck, "delete", DECK_SCHEMA);
        deck_instance(
            &c,
            "A",
            "arch-parent",
            &env.dir("a"),
            &[("archived_at", iv(1_700_000_100))],
        );
        deck_instance(
            &c,
            "B",
            "live-child",
            &env.dir("b"),
            &[("parent_session_id", tv("A"))],
        );
        deck_instance(
            &c,
            "C",
            "arch-alone",
            &env.dir("c"),
            &[("archived_at", iv(1_700_000_200_000))],
        );
    }
    let r = env.import_json(&deck, &[]);
    assert_eq!(r["summary"]["imported"], 1);
    for k in ["A", "C"] {
        assert_eq!(
            entry(&r, k)["reason"],
            "archived in agent-deck (use --include-archived)"
        );
    }
    assert!(has_note(entry(&r, "B"), "parent A is not imported"));
    let r = env.import_json(&deck, &["--include-archived"]);
    assert_eq!(r["summary"]["imported"], 2, "{r:#}");
    assert_eq!(entry(&r, "B")["action"], "unchanged");
    assert!(has_note(entry(&r, "A"), "archived (as in agent-deck)"));

    let visible = env.json(&["list", "--no-refresh"]);
    assert_eq!(visible.as_array().unwrap().len(), 1);
    let archived = env.json(&["list", "--no-refresh", "--archived"]);
    let mut titles: Vec<&str> = archived
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["title"].as_str().unwrap())
        .collect();
    titles.sort_unstable();
    assert_eq!(titles, vec!["arch-alone", "arch-parent"]);
    let a = env.show("arch-parent");
    assert_eq!(a["archived_at"], 1_700_000_100_000i64);
    assert_eq!(env.show("arch-alone")["archived_at"], 1_700_000_200_000i64);
    assert_eq!(a["status"], "stopped");
    assert_eq!(a["desired_running"], false);
    let err = env.fail(&["session", "start", "arch-parent"]);
    assert!(err.contains("archived"), "{err}");
    assert_eq!(env.json(&["status", "--no-refresh"])["total"], 1);

    // imported together, the child is linked to its archived parent
    let env2 = Env::new();
    for d in ["a", "b", "c"] {
        env2.dir(d);
    }
    let deck2 = env2.path("deck/state.db");
    std::fs::create_dir_all(deck2.parent().unwrap()).unwrap();
    std::fs::copy(&deck, &deck2).unwrap();
    // paths in the copy point into env's work dir, which still exists
    env2.import_json(&deck2, &["--include-archived"]);
    let rows = imported_rows(&env2);
    assert_eq!(rows["B"].1.as_deref(), Some(rows["A"].0.as_str()));
}

#[test]
fn accounts_only_prints_valid_toml_and_touches_no_database() {
    let env = Env::with_config("[accounts.personal]\nclaude_config_dir = \"~/.claude\"\n");
    let deck_cfg = env.path("deck-config.toml");
    std::fs::write(
        &deck_cfg,
        "default_tool = \"claude\"\n\
         [profiles.personal.claude]\nconfig_dir = \"~/.claude\"\n\
         [profiles.work.claude]\nconfig_dir = 'C:\\odd \"quoted\" dir'\n\
         [profiles.\"bad name\".claude]\nconfig_dir = \"/x\"\n\
         [profiles.\"\u{fc}n\u{ef}\".claude]\nconfig_dir = \"/u\"\n\
         [profiles.nodir]\nx = 1\n",
    )
    .unwrap();
    let from = env.path("no-agent-deck-here");
    let (from_s, cfg_s) = (
        from.to_string_lossy().into_owned(),
        deck_cfg.to_string_lossy().into_owned(),
    );
    let args = [
        "import",
        "agent-deck",
        "--from",
        from_s.as_str(),
        "--deck-config",
        cfg_s.as_str(),
        "--accounts-only",
    ];
    let text = env.ok(&args);
    assert!(
        text.starts_with(&format!("# Add to {}:\n", env.config_file().display())),
        "{text}"
    );
    assert!(!text.contains("[accounts.personal]"), "{text}");
    for l in text
        .lines()
        .filter(|l| l.contains("bad name") || l.contains('\u{fc}'))
    {
        assert!(l.starts_with('#'), "invalid name not commented out: {l}");
    }
    let v = env.json(&args);
    let toml_text = v["accounts_toml"].as_str().unwrap();
    assert!(text.ends_with(toml_text));
    // nothing was opened or created on agent-swarm's side
    assert!(!env.data_dir().exists());
    assert!(!from.exists());

    // pasting the suggestion into the config works and means what it says
    let mut cfg = std::fs::read_to_string(env.config_file()).unwrap();
    cfg.push('\n');
    cfg.push_str(&text);
    env.write_config(&cfg);
    let shown = env.json(&["config", "show"]);
    let accounts = shown["accounts"].as_object().unwrap();
    let mut names: Vec<&String> = accounts.keys().collect();
    names.sort();
    assert_eq!(names, vec!["nodir", "personal", "work"]);
    assert_eq!(
        accounts["work"]["claude_config_dir"],
        "C:\\odd \"quoted\" dir"
    );
    assert_eq!(accounts["nodir"].get("claude_config_dir"), None);

    // everything configured: says so
    std::fs::write(
        &deck_cfg,
        "[profiles.personal.claude]\nconfig_dir = \"~/.claude\"\n",
    )
    .unwrap();
    let text = env.ok(&args);
    assert!(text.contains("already configured"), "{text}");
    assert_eq!(env.json(&args)["accounts_toml"], Value::Null);
    // broken or missing agent-deck config: clear errors
    std::fs::write(&deck_cfg, "[[[").unwrap();
    let err = env.fail(&args);
    assert!(err.contains(&cfg_s), "{err}");
    let err = env.fail(&[
        "import",
        "agent-deck",
        "--from",
        from_s.as_str(),
        "--accounts-only",
    ]);
    assert!(err.contains("config.toml not found"), "{err}");
}

#[test]
fn accounts_suggestion_stays_valid_toml_for_any_profile_name() {
    let mut profiles = BTreeMap::new();
    profiles.insert("evil\nname]".to_string(), Some("/x".to_string()));
    profiles.insert("ok".to_string(), Some("/ok".to_string()));
    let t = agent_deck::accounts_toml(&profiles, &Config::default()).unwrap();
    let parsed = Config::parse(&t).unwrap_or_else(|e| panic!("{e}\n{t}"));
    assert_eq!(parsed.accounts.len(), 1);
}

// ===========================================================================
// Claude hooks
// ===========================================================================

/// A claude session `kid` with a shell parent `boss`; returns (env, kid, boss).
fn hook_env() -> (Env, String, String) {
    let env = Env::new();
    let boss = env.add("boss", &[]);
    let kid = env.add("kid", &["-c", "claude", "--parent", "boss"]);
    (env, kid, boss)
}

fn reset(db: &Db, id: &str) {
    db.set_status(id, Status::Idle, StatusSource::Hook, Some("reset"), 1)
        .unwrap();
    db.set_tool_session(id, Some("conv-0"), false).unwrap();
}

struct HookCase {
    event: &'static str,
    payload: Value,
    status: &'static str,
    detail: Option<&'static str>,
    conv: &'static str,
    resumable: bool,
}

fn case(
    event: &'static str,
    payload: Value,
    status: &'static str,
    detail: Option<&'static str>,
    conv: &'static str,
    resumable: bool,
) -> HookCase {
    HookCase {
        event,
        payload,
        status,
        detail,
        conv,
        resumable,
    }
}

#[test]
fn every_hook_event_and_payload_maps_to_the_documented_status() {
    let (env, kid, boss) = hook_env();
    let db = env.db();
    // `None` detail with status "idle" and conv-0/false: nothing changes
    let unchanged =
        |ev: &'static str, p: Value| case(ev, p, "idle", Some("reset"), "conv-0", false);
    let cases = [
        case(
            "SessionStart",
            json!({"session_id": "conv-1", "source": "startup"}),
            "idle",
            Some("startup"),
            "conv-1",
            false,
        ),
        case(
            "SessionStart",
            json!({"session_id": "conv-2", "source": "resume"}),
            "idle",
            Some("resume"),
            "conv-2",
            true,
        ),
        case(
            "SessionStart",
            json!({"source": "compact"}),
            "idle",
            Some("compact"),
            "conv-0",
            true,
        ),
        case(
            "SessionStart",
            json!({"source": "fork"}),
            "idle",
            Some("fork"),
            "conv-0",
            true,
        ),
        case(
            "SessionStart",
            json!({"session_id": "conv-3", "source": "clear"}),
            "idle",
            Some("clear"),
            "conv-3",
            false,
        ),
        case("SessionStart", json!({}), "idle", None, "conv-0", false),
        case(
            "UserPromptSubmit",
            json!({"session_id": "conv-0", "prompt": "hi"}),
            "running",
            None,
            "conv-0",
            true,
        ),
        case(
            "PreToolUse",
            json!({"tool_name": "Bash", "tool_input": {"command": "ls"}}),
            "running",
            None,
            "conv-0",
            true,
        ),
        case(
            "PostToolUse",
            json!({"tool_name": "Bash", "tool_response": {"x": [1, 2]}}),
            "running",
            None,
            "conv-0",
            true,
        ),
        case(
            "PermissionRequest",
            json!({"tool_name": "Edit"}),
            "waiting",
            Some("permission_prompt: Edit"),
            "conv-0",
            false,
        ),
        case(
            "PermissionRequest",
            json!({}),
            "waiting",
            Some("permission_prompt"),
            "conv-0",
            false,
        ),
        case(
            "Notification",
            json!({"notification_type": "permission_prompt", "message": "m"}),
            "waiting",
            Some("permission_prompt"),
            "conv-0",
            false,
        ),
        case(
            "Notification",
            json!({"notification_type": "elicitation_dialog"}),
            "waiting",
            Some("elicitation_dialog"),
            "conv-0",
            false,
        ),
        case(
            "Notification",
            json!({"notification_type": "elicitation_url_dialog"}),
            "waiting",
            Some("elicitation_url_dialog"),
            "conv-0",
            false,
        ),
        case(
            "Notification",
            json!({"notification_type": "agent_needs_input"}),
            "waiting",
            Some("agent_needs_input"),
            "conv-0",
            false,
        ),
        unchanged("Notification", json!({"notification_type": "idle_prompt"})),
        unchanged("Notification", json!({"notification_type": "auth_success"})),
        unchanged("Notification", json!({})),
        case(
            "Stop",
            json!({"stop_hook_active": false}),
            "waiting",
            Some("turn-complete"),
            "conv-0",
            true,
        ),
        case(
            "StopFailure",
            json!({"error": "rate_limit"}),
            "error",
            Some("api error: rate_limit"),
            "conv-0",
            false,
        ),
        case(
            "StopFailure",
            json!({}),
            "error",
            Some("api error: unknown"),
            "conv-0",
            false,
        ),
        unchanged("SessionEnd", json!({"reason": "clear"})),
        unchanged("SessionEnd", json!({"reason": "resume"})),
        case(
            "SessionEnd",
            json!({"reason": "logout"}),
            "stopped",
            Some("claude exited (logout)"),
            "conv-0",
            false,
        ),
        case(
            "SessionEnd",
            json!({"reason": "prompt_input_exit"}),
            "stopped",
            Some("claude exited (prompt_input_exit)"),
            "conv-0",
            false,
        ),
        case(
            "SessionEnd",
            json!({}),
            "stopped",
            Some("claude exited (other)"),
            "conv-0",
            false,
        ),
        // spellings of the event argument
        case(
            "session-start",
            json!({"source": "startup"}),
            "idle",
            Some("startup"),
            "conv-0",
            false,
        ),
        case(
            "SESSION_START",
            json!({"source": "startup"}),
            "idle",
            Some("startup"),
            "conv-0",
            false,
        ),
        case(
            "user_prompt_submit",
            json!({}),
            "running",
            None,
            "conv-0",
            true,
        ),
        // unknown argument: the payload's event name decides
        case(
            "Bogus",
            json!({"hook_event_name": "Stop"}),
            "waiting",
            Some("turn-complete"),
            "conv-0",
            true,
        ),
        case(
            "",
            json!({"hook_event_name": "PreToolUse"}),
            "running",
            None,
            "conv-0",
            true,
        ),
        unchanged("Bogus", json!({"hook_event_name": "AlsoBogus"})),
        // a known argument wins over the payload's name
        case(
            "Stop",
            json!({"hook_event_name": "SessionStart"}),
            "waiting",
            Some("turn-complete"),
            "conv-0",
            true,
        ),
        // an empty conversation id never erases the known one
        case(
            "Stop",
            json!({"session_id": ""}),
            "waiting",
            Some("turn-complete"),
            "conv-0",
            true,
        ),
    ];
    for c in &cases {
        reset(&db, &kid);
        let before = db.get_session(&kid).unwrap().unwrap();
        env.hook_json(c.event, &kid, &c.payload)
            .assert_silent_success(c.event);
        let s = db.get_session(&kid).unwrap().unwrap();
        let ctx = format!("{} {}", c.event, c.payload);
        assert_eq!(s.status.as_str(), c.status, "{ctx}");
        assert_eq!(s.status_detail.as_deref(), c.detail, "{ctx}");
        assert_eq!(s.tool_session_id.as_deref(), Some(c.conv), "{ctx}");
        assert_eq!(s.tool_resumable, c.resumable, "{ctx}");
        let changed = s.status != before.status || s.status_detail != before.status_detail;
        if changed {
            assert_eq!(s.status_source, StatusSource::Hook, "{ctx}");
            assert!(s.status_rev > before.status_rev, "{ctx}");
        } else if s.tool_session_id == before.tool_session_id
            && s.tool_resumable == before.tool_resumable
        {
            assert_eq!(
                s.status_rev, before.status_rev,
                "{ctx}: a no-op hook wrote a status"
            );
        }
    }
    // only the API errors reached the parent
    let inbox = db.peek_inbox(&boss).unwrap();
    let bodies: Vec<String> = inbox
        .iter()
        .map(|i| format!("{} {}", i.kind, i.body))
        .collect();
    assert_eq!(inbox.len(), 2, "{bodies:#?}");
    assert!(
        bodies[0].starts_with("error ") && bodies[0].contains("API error: rate_limit"),
        "{bodies:?}"
    );
    assert!(bodies[1].contains("API error: unknown"), "{bodies:?}");
}

#[test]
fn stopped_sessions_ignore_late_hooks_until_a_new_process_starts() {
    let (env, kid, _) = hook_env();
    let db = env.db();
    for source in [StatusSource::User, StatusSource::Tmux] {
        for status in [Status::Stopped, Status::Error] {
            db.set_status(&kid, status, source, Some("declared"), 1)
                .unwrap();
            let r = rev(&db, &kid);
            for ev in [
                "PreToolUse",
                "Stop",
                "Notification",
                "StopFailure",
                "SessionEnd",
                "UserPromptSubmit",
            ] {
                env.hook_json(ev, &kid, &json!({"notification_type": "permission_prompt"}))
                    .assert_silent_success(ev);
            }
            let s = db.get_session(&kid).unwrap().unwrap();
            assert_eq!((s.status, s.status_rev), (status, r), "{source} {status}");
            env.hook_json("SessionStart", &kid, &json!({"source": "startup"}))
                .assert_silent_success("SessionStart");
            assert_eq!(db.get_session(&kid).unwrap().unwrap().status, Status::Idle);
        }
    }
    // an error reported by a hook (API error) does not block later hooks
    db.set_status(&kid, Status::Error, StatusSource::Hook, None, 1)
        .unwrap();
    env.hook_json("PostToolUse", &kid, &json!({}))
        .assert_silent_success("PostToolUse");
    assert_eq!(
        db.get_session(&kid).unwrap().unwrap().status,
        Status::Running
    );
}

#[test]
fn stale_or_future_generations_are_dropped() {
    let (env, kid, _) = hook_env();
    let db = env.db();
    db.conn()
        .execute("UPDATE sessions SET launch_gen = 3 WHERE id = ?1", [&kid])
        .unwrap();
    reset(&db, &kid);
    for gen_arg in ["2", "4", "-1", "0"] {
        let r = rev(&db, &kid);
        let o = run(
            env.hook_cmd("SessionEnd", &kid, &["--gen", gen_arg]),
            Some(br#"{"reason":"other"}"#.to_vec()),
        );
        o.assert_silent_success(gen_arg);
        assert_eq!(rev(&db, &kid), r, "--gen {gen_arg} was applied");
    }
    let o = run(
        env.hook_cmd("Stop", &kid, &["--gen", "3"]),
        Some(b"{}".to_vec()),
    );
    o.assert_silent_success("current gen");
    assert_eq!(
        db.get_session(&kid).unwrap().unwrap().status,
        Status::Waiting
    );
    // without --gen (older hook commands) the hook applies
    env.hook_json("PreToolUse", &kid, &json!({}))
        .assert_silent_success("no gen");
    assert_eq!(
        db.get_session(&kid).unwrap().unwrap().status,
        Status::Running
    );
}

#[test]
fn bad_arguments_and_missing_session_ids_are_silent_no_ops() {
    let (env, kid, _) = hook_env();
    let db = env.db();
    reset(&db, &kid);
    let r = rev(&db, &kid);
    let data = env.data_dir().to_string_lossy().into_owned();
    let (k, data) = (kid.as_str(), data.as_str());
    for args in [
        vec!["hook"],
        vec!["hook", "--help"],
        vec!["hook", "--version"],
        vec!["hook", "Stop", "--data-dir", data],
        vec![
            "hook",
            "Stop",
            "--session",
            k,
            "--gen",
            "abc",
            "--data-dir",
            data,
        ],
        vec![
            "hook",
            "Stop",
            "--session",
            k,
            "--gen",
            "1",
            "--gen",
            "2",
            "--data-dir",
            data,
        ],
        vec![
            "hook",
            "Stop",
            "--session",
            k,
            "--gen",
            "99999999999999999999",
            "--data-dir",
            data,
        ],
        vec![
            "hook",
            "Stop",
            "--session",
            k,
            "--bogus",
            "--data-dir",
            data,
        ],
        vec!["hook", "Stop", "--session", k, "--data-dir"],
        vec!["hook", "Stop", "extra", "--session", k, "--data-dir", data],
    ] {
        let mut c = env.cmd();
        c.args(&args);
        run(c, Some(b"{}".to_vec())).assert_silent_success(&format!("{args:?}"));
        assert_eq!(rev(&db, &kid), r, "{args:?} changed the session");
    }
    // the session id falls back to $AGENT_SWARM_SESSION_ID (also for --session "")
    for session_arg in [None, Some("")] {
        reset(&db, &kid);
        let mut c = env.cmd();
        c.env("AGENT_SWARM_SESSION_ID", k)
            .args(["hook", "Stop", "--data-dir", data]);
        if let Some(s) = session_arg {
            c.args(["--session", s]);
        }
        run(c, Some(b"{}".to_vec())).assert_silent_success("env session");
        assert_eq!(
            db.get_session(&kid).unwrap().unwrap().status,
            Status::Waiting,
            "{session_arg:?}"
        );
    }
    // without --data-dir the hook finds the store through AGENT_SWARM_DATA_DIR
    reset(&db, &kid);
    let mut c = env.cmd();
    c.args(["hook", "PreToolUse", "--session", &kid]);
    run(c, Some(b"{}".to_vec())).assert_silent_success("env data dir");
    assert_eq!(
        db.get_session(&kid).unwrap().unwrap().status,
        Status::Running
    );
}

#[test]
fn hostile_stdin_never_breaks_the_hook() {
    let (env, kid, _) = hook_env();
    let db = env.db();
    let mut big = b"{\"last_assistant_message\":\"".to_vec();
    big.resize(40 << 20, b'a');
    let nested = format!(
        "{{\"future\":{}{}}}",
        "[".repeat(300_000),
        "]".repeat(300_000)
    );
    let mut noise = vec![0u8; 1 << 20];
    let mut x: u32 = 0x1234_5678;
    for b in &mut noise {
        x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        *b = (x >> 24) as u8;
    }
    let cases = [
        ("empty", vec![]),
        ("whitespace", b" \n\t\r\n".to_vec()),
        ("null", b"null".to_vec()),
        ("array", b"[]".to_vec()),
        ("number", b"42".to_vec()),
        ("string", b"\"Stop\"".to_vec()),
        (
            "truncated",
            br#"{"session_id":"conv-x","last_assistant_mess"#.to_vec(),
        ),
        ("bom", b"\xEF\xBB\xBF{\"session_id\":\"conv-bom\"}".to_vec()),
        (
            "wrong types",
            br#"{"session_id":5,"source":{"a":1},"reason":[1]}"#.to_vec(),
        ),
        ("deep nesting", nested.into_bytes()),
        (
            "invalid utf-8",
            b"{\"last_assistant_message\":\"\xff\xfe\"}".to_vec(),
        ),
        ("nul bytes", vec![0; 4096]),
        ("noise", noise),
        ("40 MiB unterminated", big),
    ];
    for (name, payload) in cases {
        reset(&db, &kid);
        let o = run(env.hook_cmd("Stop", &kid, &[]), Some(payload));
        o.assert_silent_success(name);
        assert!(
            o.elapsed < Duration::from_secs(30),
            "{name}: {:?}",
            o.elapsed
        );
        // the event still applies; the unusable payload is ignored
        let s = db.get_session(&kid).unwrap().unwrap();
        assert_eq!(s.status, Status::Waiting, "{name}");
        assert_eq!(s.tool_session_id.as_deref(), Some("conv-0"), "{name}");
    }
    assert_eq!(db.quick_check().unwrap(), "ok");
}

#[test]
fn a_hook_never_creates_a_store_but_upgrades_an_old_one() {
    let env = Env::new();
    std::fs::create_dir_all(env.data_dir()).unwrap();
    env.hook_json("Stop", "whoever", &json!({}))
        .assert_silent_success("no store");
    assert!(
        snapshot(&env.data_dir(), false).is_empty(),
        "the hook created files"
    );
    assert!(
        !env.cache_dir().exists(),
        "the hook wrote a log for a normal no-op"
    );

    // a v2 store left by an older release is left alone by a hook (e6a7226:
    // a hook never migrates; its update is dropped), and migrated by the
    // next agent-swarm command
    {
        let c = v2_store(&env.db_path());
        v1_insert(&c, &v1_row("v2-kid", "kid", "idle", 1));
    }
    let before = std::fs::read(env.db_path()).unwrap();
    env.hook_json("PreToolUse", "v2-kid", &json!({"session_id": "conv-v2"}))
        .assert_silent_success("v2 store");
    assert!(
        std::fs::read(env.db_path()).unwrap() == before,
        "a hook wrote to a store of another schema version"
    );
    let db = env.db();
    assert_eq!(db.schema_version().unwrap(), SCHEMA_VERSION);
    let s = db.get_session("v2-kid").unwrap().unwrap();
    assert_eq!(
        (s.status, s.tool_session_id.as_deref()),
        (Status::Idle, Some("conv-v2-kid"))
    );
}

#[test]
fn a_hook_waits_out_a_short_write_lock_and_still_applies() {
    let (env, kid, _) = hook_env();
    let db = env.db();
    reset(&db, &kid);
    let before = metric_count(&db, "hook.total");
    let locker = Connection::open(env.db_path()).unwrap();
    locker.execute_batch("BEGIN IMMEDIATE").unwrap();
    let mut r = spawn(env.hook_cmd("PreToolUse", &kid, &[]), Some(b"{}".to_vec()));
    let held = Instant::now();
    while held.elapsed() < Duration::from_millis(700) {
        assert!(!r.exited(), "the hook gave up while the store was locked");
        std::thread::sleep(Duration::from_millis(20));
    }
    locker.execute_batch("COMMIT").unwrap();
    let o = r.finish(CMD_TIMEOUT);
    o.assert_silent_success("locked store");
    assert!(o.elapsed < Duration::from_secs(5), "{:?}", o.elapsed);
    assert_eq!(
        db.get_session(&kid).unwrap().unwrap().status,
        Status::Running
    );
    assert_eq!(metric_count(&db, "hook.total") - before, 1);
}

#[test]
fn a_hook_on_an_unwritable_store_stays_silent() {
    if !perms_apply() {
        return;
    }
    let (env, kid, _) = hook_env();
    std::fs::set_permissions(env.db_path(), std::fs::Permissions::from_mode(0o444)).unwrap();
    let o = env.hook_json("Stop", &kid, &json!({}));
    std::fs::set_permissions(env.db_path(), std::fs::Permissions::from_mode(0o644)).unwrap();
    o.assert_silent_success("read-only store");
    assert!(o.elapsed < Duration::from_secs(10));
}

#[test]
fn a_hook_never_stalls_behind_a_long_write_lock() {
    let (env, kid, _) = hook_env();
    let locker = Connection::open(env.db_path()).unwrap();
    locker.execute_batch("BEGIN IMMEDIATE").unwrap();
    let o = env.hook_json("PreToolUse", &kid, &json!({}));
    locker.execute_batch("ROLLBACK").unwrap();
    o.assert_silent_success("locked store");
    // e6a7226: a hook waits at most 1 s for a lock (then its update is
    // dropped), never the 5 s busy timeout: 1 s plus the process start of a
    // debug build on a loaded machine (this test used to require < 1 s)
    assert!(
        o.elapsed < Duration::from_secs(3),
        "stalled for {:?}",
        o.elapsed
    );
    assert_ne!(
        env.db().get_session(&kid).unwrap().unwrap().status,
        Status::Running,
        "the update was not dropped"
    );
}

#[test]
fn hook_latency_is_bounded() {
    let (env, kid, _) = hook_env();
    let mut times: Vec<Duration> = Vec::new();
    for i in 0..60 {
        let ev = ["PreToolUse", "PostToolUse", "Stop", "UserPromptSubmit"][i % 4];
        let o = env.hook_json(
            ev,
            &kid,
            &json!({"session_id": "conv-l", "tool_name": "Bash"}),
        );
        o.assert_silent_success(ev);
        times.push(o.elapsed);
    }
    times.sort();
    let pct = |p: usize| times[(times.len() - 1) * p / 100];
    let (p50, p95, max) = (pct(50), pct(95), *times.last().unwrap());
    let m = env
        .db()
        .list_metrics()
        .unwrap()
        .into_iter()
        .find(|m| m.name == "hook.total")
        .unwrap();
    eprintln!(
        "hook wall time over {} calls (debug build, process start included): p50 {p50:?}, p95 {p95:?}, max {max:?}; \
         in-process hook.total: mean {} us, max {} us",
        times.len(),
        m.total_us / m.count.max(1),
        m.max_us
    );
    assert!(max < Duration::from_secs(3), "slowest hook took {max:?}");
    assert!(p50 < Duration::from_millis(500), "median hook took {p50:?}");
    assert!(
        m.max_us < 2_000_000,
        "in-process hook work took {} us",
        m.max_us
    );
}

// ----- sentinel / NEED: / question parsing ----------------------------------

#[test]
fn done_sentinel_parsing_edge_cases() {
    let d = |s: &str| identity::parse_done(s).map(|m| (m.ok, m.summary));
    let ok = |s: &str| Some((true, s.to_string()));
    assert_eq!(
        d("work\r\n===AGENT_SWARM_DONE=== status=ok summary=crlf done\r\n"),
        ok("crlf done")
    );
    assert_eq!(
        d("===AGENT_SWARM_DONE=== status=fail summary=spaces   \t "),
        Some((false, "spaces".into()))
    );
    assert_eq!(
        d("  \t===AGENT_SWARM_DONE===\tstatus=ok\tsummary=tabs"),
        ok("tabs")
    );
    assert_eq!(
        d("===AGENT_SWARM_DONE===status=ok summary=tight"),
        ok("tight")
    );
    assert_eq!(
        d("===AGENT_SWARM_DONE=== status=ok summary=summary=x"),
        ok("summary=x")
    );
    assert_eq!(
        d("===AGENT_SWARM_DONE=== status=ok just words"),
        ok("just words")
    );
    assert_eq!(d("===AGENT_SWARM_DONE=== status=ok"), ok(""));
    // several sentinels: the last one counts, even with text after it
    assert_eq!(
        d(
            "===AGENT_SWARM_DONE=== status=fail summary=first\nmore\n===AGENT_SWARM_DONE=== status=ok summary=second\ntrailing"
        ),
        ok("second")
    );
    // not sentinels
    for s in [
        "> ===AGENT_SWARM_DONE=== status=ok summary=quoted",
        "===AGENT_SWARM_DONE=== status=OK summary=caps",
        "===AGENT_SWARM_DONE=== status=<ok|fail> summary=<one-line summary>",
        "text ===AGENT_SWARM_DONE=== status=ok summary=mid-line",
        "==AGENT_SWARM_DONE== status=ok",
        "",
    ] {
        assert_eq!(d(s), None, "{s:?}");
    }
    // pinned: the parser is not markdown-aware; a sentinel inside a code
    // fence counts, and a bare CR is not a line break
    assert_eq!(
        d("```\n===AGENT_SWARM_DONE=== status=ok summary=fenced\n```"),
        ok("fenced")
    );
    assert_eq!(d("line\r===AGENT_SWARM_DONE=== status=ok summary=cr"), None);
    // a huge summary is kept whole (it is one line)
    let long = "s".repeat(100_000);
    assert_eq!(
        d(&format!("{DONE_SENTINEL} status=ok summary={long}")),
        ok(&long)
    );
}

#[test]
fn urgent_detection_edge_cases() {
    let u = |s: &str, done: bool| hook::detect_urgent(s, done);
    let some = |s: &str| Some(s.to_string());
    assert_eq!(u("a\r\nNEED: crlf\r\nb", false), some("NEED: crlf"));
    assert_eq!(u("  \tNEED: indented  ", false), some("NEED: indented"));
    assert_eq!(u("NEED: first\nNEED: second", false), some("NEED: first"));
    assert_eq!(
        u("Which one?  \t\r\n\n", false),
        some("question: Which one?")
    );
    assert_eq!(u("?", false), some("question: ?"));
    assert_eq!(
        u(
            "NEED: key\n===AGENT_SWARM_DONE=== status=ok summary=x",
            true
        ),
        some("NEED: key")
    );
    for s in [
        "need: lowercase",
        "NEED : spaced",
        "All done.",
        "Why? Because.",
        "Run:\n```\nls foo?\n```",
        "",
    ] {
        assert_eq!(u(s, false), None, "{s:?}");
    }
    assert_eq!(
        u("Ready?\n===AGENT_SWARM_DONE=== status=ok summary=x", true),
        None
    );
    // pinned gaps: markdown emphasis and CJK question marks are not seen,
    // fenced lines are
    assert_eq!(u("**NEED:** bold", false), None);
    assert_eq!(u("\u{3069}\u{3061}\u{3089}\u{ff1f}", false), None);
    assert_eq!(u("```text\nNEED: fenced\n```", false), some("NEED: fenced"));
    // long lines are cut on a character boundary
    let r = u(&format!("NEED: {}", "\u{e9}".repeat(1000)), false).unwrap();
    assert_eq!(r.chars().count(), 300);
    assert!(r.ends_with('\u{2026}'));
    let r = u(&format!("{}?", "\u{fc}".repeat(1000)), false).unwrap();
    assert!(r.starts_with("question: "));
    assert_eq!(r.chars().count(), 300 + "question: ".len());
}

#[test]
fn stop_payloads_reach_the_parent_inbox_cleanly() {
    let (env, kid, boss) = hook_env();
    let db = env.db();
    let stop = |msg: &str| {
        env.hook_json(
            "Stop",
            &kid,
            &json!({"session_id": "conv-k", "last_assistant_message": msg}),
        )
        .assert_silent_success("Stop");
    };
    let drain = || db.drain_inbox(&boss).unwrap();
    let notices = || -> Vec<String> {
        db.pending_wakes()
            .unwrap()
            .into_iter()
            .map(|w| w.notice.unwrap_or_default())
            .collect()
    };

    stop(
        "Step one.\r\nNEED: the staging password\r\n===AGENT_SWARM_DONE=== status=ok summary=half done  \r\n",
    );
    let mut n = notices();
    n.sort();
    assert_eq!(
        n,
        vec![
            "done status=ok summary=half done",
            "urgent NEED: the staging password"
        ]
    );
    for it in drain() {
        assert!(!it.body.contains('\r'), "{:?}", it.body);
        assert_eq!(it.from_session_id.as_deref(), Some(kid.as_str()));
    }
    // two sentinels: one item, the last verdict
    stop(
        "===AGENT_SWARM_DONE=== status=fail summary=first\n===AGENT_SWARM_DONE=== status=ok summary=second",
    );
    let items = drain();
    assert_eq!(items.len(), 1);
    assert!(
        items[0].body.contains("done status=ok: second"),
        "{}",
        items[0].body
    );
    // a trailing question without sentinel
    stop("I see two options.\nShall I take the first one?   \n\n");
    let items = drain();
    assert_eq!(items.len(), 1);
    assert!(
        items[0]
            .body
            .ends_with("question: Shall I take the first one?"),
        "{}",
        items[0].body
    );
    // nothing to report
    stop("All good.");
    assert!(drain().is_empty());
    // invalid UTF-8 inside the JSON: payload dropped, the event still applies
    let o = env.hook("Stop", &kid, b"{\"last_assistant_message\":\"NEED: \xff\"}");
    o.assert_silent_success("invalid utf-8");
    assert!(drain().is_empty());
    assert_eq!(
        db.get_session(&kid).unwrap().unwrap().status,
        Status::Waiting
    );
}

#[test]
fn a_lone_surrogate_escape_does_not_lose_the_done_sentinel() {
    let (env, kid, boss) = hook_env();
    let o = env.hook(
        "Stop",
        &kid,
        br#"{"session_id":"conv-s","last_assistant_message":"cut \ud83d\n===AGENT_SWARM_DONE=== status=ok summary=surrogate"}"#,
    );
    o.assert_silent_success("surrogate");
    let db = env.db();
    let items = db.peek_inbox(&boss).unwrap();
    assert_eq!(items.len(), 1, "done item lost");
    assert!(items[0].body.contains("surrogate"));
    assert_eq!(
        db.get_session(&kid)
            .unwrap()
            .unwrap()
            .tool_session_id
            .as_deref(),
        Some("conv-s")
    );
}

#[test]
fn one_mistyped_field_does_not_lose_the_rest_of_the_payload() {
    let (env, kid, boss) = hook_env();
    let o = env.hook(
        "Stop",
        &kid,
        br#"{"session_id":"conv-t","tool_name":{"unexpected":"object"},"last_assistant_message":"NEED: typed"}"#,
    );
    o.assert_silent_success("mistyped");
    let db = env.db();
    assert_eq!(db.peek_inbox(&boss).unwrap().len(), 1, "NEED: lost");
    assert_eq!(
        db.get_session(&kid)
            .unwrap()
            .unwrap()
            .tool_session_id
            .as_deref(),
        Some("conv-t")
    );
}

// ===========================================================================
// Properties of the pure helpers
// ===========================================================================

fn config_strategy() -> impl Strategy<Value = Config> {
    let ints = (
        1u32..,
        100u64..=i64::MAX as u64,
        20u16..,
        5u16..,
        0u64..=i64::MAX as u64,
        100u64..=i64::MAX as u64,
        1u64..=i64::MAX as u64,
        any::<u32>(),
    );
    let strings = (
        "[a-z][a-z0-9._-]{0,30}",
        "[A-Z]-[a-z]",
        prop::sample::select(vec![
            "error", "warn", "info", "debug", "trace", "WARNING", "Off",
        ]),
        prop::collection::btree_map(any::<String>(), any::<String>(), 0..4),
        prop::collection::vec(any::<String>(), 0..4),
        "[^\\x00-\\x20]{1,40}",
        any::<(bool, bool, bool)>(),
    );
    (ints, strings).prop_filter_map("invalid", |(i, s)| {
        let mut c = Config::default();
        c.tmux.socket_name = s.0;
        c.tmux.history_limit = i.0;
        c.tmux.command_timeout_ms = i.1;
        c.tmux.width = i.2;
        c.tmux.height = i.3;
        c.tmux.send_enter_delay_ms = i.4;
        c.status.interval_ms = i.5;
        c.log.max_size_mb = i.6;
        c.log.max_files = i.7;
        c.tmux.detach_key = s.1;
        c.log.level = s.2.to_string();
        c.tmux.load_user_config = s.6.0;
        c.tmux.protect_panes = s.6.1;
        c.inbox.wake_parents = s.6.2;
        c.accounts.insert(
            "acc".into(),
            AccountConfig {
                claude_config_dir: Some(s.5),
                env: s.3.clone(),
            },
        );
        c.tools.insert(
            "tool-x".into(),
            ToolConfig {
                command: "x".into(),
                args: s.4,
                env: s.3,
            },
        );
        c.validate().is_ok().then_some(c)
    })
}

proptest! {
    #![proptest_config(ProptestConfig {
        cases: 256,
        failure_persistence: None,
        ..ProptestConfig::default()
    })]

    /// `config show` output (pretty TOML) parses back to the same config.
    #[test]
    fn prop_config_round_trips_through_toml(c in config_strategy()) {
        let text = toml::to_string_pretty(&c).unwrap();
        let back = Config::parse(&text);
        prop_assert_eq!(back.as_ref(), Ok(&c), "{}", text);
    }

    #[test]
    fn prop_clean_title_gives_valid_titles(raw in any::<String>(), pad in prop::collection::vec(any::<char>(), 0..300)) {
        let raw = format!("{raw}{}", pad.into_iter().collect::<String>());
        match agent_deck::clean_title(&raw) {
            None => prop_assert!(raw.chars().all(|c| c.is_control() || c.is_whitespace())),
            Some(t) => {
                prop_assert!(!t.is_empty());
                prop_assert!(!t.chars().any(char::is_control));
                prop_assert_eq!(t.trim(), t.as_str());
                prop_assert!(t.chars().count() <= 190);
            }
        }
    }

    #[test]
    fn prop_assign_title_never_returns_a_taken_title(
        base in "[a-z]{1,6}",
        id in "[0-9a-fA-F]{0,10}(-[0-9a-f]{0,6})?",
        block in prop::collection::vec(any::<bool>(), 0..14),
    ) {
        let tag: String = id.chars().filter(char::is_ascii_alphanumeric).map(|c| c.to_ascii_lowercase()).collect();
        let mut candidates = vec![base.clone()];
        for len in [4, 8] {
            if let Some(t) = tag.get(..len) {
                candidates.push(format!("{base}-{t}"));
            }
        }
        candidates.extend((2..12).map(|n| format!("{base}-{n}")));
        let taken: HashSet<String> = candidates.iter().zip(&block).filter(|(_, b)| **b).map(|(c, _)| c.clone()).collect();
        let t = agent_deck::assign_title(&base, &id, &taken);
        prop_assert!(!taken.contains(&t));
        prop_assert!(t.starts_with(&base));
        if !taken.contains(&base) {
            prop_assert_eq!(t, base);
        }
    }

    #[test]
    fn prop_group_names_are_valid_agent_swarm_groups(path in "[a-zA-Z0-9 /\\t\\x00-\\x08\u{fc}-]{0,160}") {
        let groups = [DeckGroup { path: "a".into(), name: "A/x".into(), expanded: true, sort_order: 0 }];
        if let Some(n) = agent_deck::group_name(&path, &groups) {
            prop_assert!(!n.is_empty());
            prop_assert!(n.len() <= 100);
            prop_assert!(!n.chars().any(char::is_control));
            prop_assert_eq!(n.trim(), n.as_str());
        }
    }

    #[test]
    fn prop_to_ms_handles_every_i64(v in any::<i64>()) {
        let r = agent_deck::to_ms(v);
        if v <= 0 {
            prop_assert_eq!(r, None);
        } else if v < 100_000_000_000 {
            prop_assert_eq!(r, Some(v * 1000));
        } else {
            prop_assert_eq!(r, Some(v));
        }
    }

    #[test]
    fn prop_an_appended_sentinel_is_always_found(prefix in any::<String>(), ok in any::<bool>(), summary in "[a-zA-Z0-9 ,.:=_-]{0,80}") {
        let status = if ok { "ok" } else { "fail" };
        let msg = format!("{prefix}\n{DONE_SENTINEL} status={status} summary={summary}\n");
        let m = identity::parse_done(&msg).unwrap();
        prop_assert_eq!(m.ok, ok);
        prop_assert_eq!(m.summary.as_str(), summary.trim());
    }

    #[test]
    fn prop_urgent_text_is_one_bounded_line(msg in any::<String>(), tail in prop::sample::select(vec!["", "?", "\nNEED: x", "?\r\n", " ?\t"]), done in any::<bool>()) {
        let msg = format!("{msg}{tail}");
        if let Some(u) = hook::detect_urgent(&msg, done) {
            prop_assert!(!u.contains('\n'));
            prop_assert!(u.chars().count() <= 300 + "question: ".len());
        }
        let _ = identity::parse_done(&msg);
    }

    #[test]
    fn prop_event_names_parse_in_any_spelling(idx in 0usize..9, mask in prop::collection::vec(0u8..4, 0..40)) {
        let names = ["SessionStart", "UserPromptSubmit", "PreToolUse", "PostToolUse", "PermissionRequest", "Notification", "Stop", "StopFailure", "SessionEnd"];
        let name = names[idx];
        let mut s = String::new();
        for (i, c) in name.chars().enumerate() {
            match mask.get(i).copied().unwrap_or(0) {
                1 => s.push('-'),
                2 => s.push('_'),
                _ => {}
            }
            if mask.get(i) == Some(&3) {
                s.push(c.to_ascii_lowercase());
            } else {
                s.push(c.to_ascii_uppercase());
            }
        }
        prop_assert_eq!(HookEvent::parse(&s).map(|e| e.as_str()), Some(name));
    }
}
