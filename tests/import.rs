//! `agent-swarm import agent-deck` against a synthetic agent-deck database
//! that uses agent-deck 1.16's schema. No real agent-deck data is used.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use common::{Env, secs};
use rusqlite::{Connection, params};
use serde_json::Value;

/// The agent-deck tables the importer reads, as agent-deck 1.16 creates them.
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

const U_API: &str = "11111111-aaaa-4aaa-8aaa-000000000001";
const U_WORKER: &str = "22222222-bbbb-4bbb-8bbb-000000000002";
const U_OTHER: &str = "66666666-ffff-4fff-8fff-000000000006";
const U_ARCHIVED: &str = "77777777-abab-4bab-8bab-000000000007";

struct Inst {
    id: &'static str,
    title: &'static str,
    /// Directory under the test's work dir ("" = a missing directory).
    dir: &'static str,
    group: &'static str,
    tool: &'static str,
    account: &'static str,
    parent: &'static str,
    archived_at: i64,
    conv: Option<&'static str>,
    created: i64,
}

fn inst(id: &'static str, title: &'static str, dir: &'static str, tool: &'static str) -> Inst {
    Inst {
        id,
        title,
        dir,
        group: "",
        tool,
        account: "",
        parent: "",
        archived_at: 0,
        conv: None,
        created: 1_700_000_000,
    }
}

/// The synthetic agent-deck sessions: duplicate titles (`shell` in three
/// groups, `other` twice in one), a parent link,
/// accounts with and without an agent-swarm counterpart, an archived row,
/// an unknown tool, a missing directory and an empty title.
fn fixture_instances() -> Vec<Inst> {
    vec![
        Inst {
            group: "work/api",
            account: "personal",
            conv: Some(U_API),
            created: 1_700_000_001,
            ..inst("aaaa1111-1700000001", "api", "api-dir", "claude")
        },
        Inst {
            group: "work/api",
            account: "work",
            parent: "aaaa1111-1700000001",
            conv: Some(U_WORKER),
            created: 1_700_000_002,
            ..inst("bbbb2222-1700000002", "worker", "api-dir", "claude")
        },
        Inst {
            group: "work",
            created: 1_700_000_003,
            ..inst("cccc3333-1700000003", "shell", "misc", "shell")
        },
        Inst {
            group: "play",
            created: 1_700_000_004,
            ..inst("dddd4444-1700000004", "shell", "misc", "shell")
        },
        Inst {
            created: 1_700_000_005,
            ..inst("eeee5555-1700000005", "shell", "misc", "shell")
        },
        Inst {
            group: "play",
            created: 1_700_000_006,
            ..inst("ffff6666-1700000006", "other", "play-dir", "claude")
        },
        Inst {
            group: "play",
            archived_at: 1_700_000_100,
            conv: Some(U_ARCHIVED),
            created: 1_700_000_007,
            ..inst("abab7777-1700000007", "other", "play-dir", "claude")
        },
        Inst {
            created: 1_700_000_008,
            ..inst("acac8888-1700000008", "gem", "misc", "gemini")
        },
        Inst {
            created: 1_700_000_009,
            ..inst("adad9999-1700000009", "gone", "", "shell")
        },
        Inst {
            created: 1_700_000_010,
            ..inst("aeae0000-1700000010", "  ", "misc", "shell")
        },
        Inst {
            parent: "acac8888-1700000008",
            created: 1_700_000_011,
            ..inst("afaf1111-1700000011", "orphan-kid", "misc", "shell")
        },
    ]
}

struct Deck {
    dir: PathBuf,
    db: PathBuf,
    config: PathBuf,
    /// Kept open so the WAL stays in use, as with a running agent-deck.
    _conn: Connection,
}

fn build_deck(env: &Env, journal: &str) -> Deck {
    for d in ["api-dir", "misc", "play-dir"] {
        std::fs::create_dir_all(env.work.join(d)).unwrap();
    }
    let dir = env.root.path().join("agent-deck");
    let prof = dir.join("profiles/default");
    std::fs::create_dir_all(&prof).unwrap();
    let db = prof.join("state.db");
    let conn = Connection::open(&db).unwrap();
    let mode: String = conn
        .query_row(&format!("PRAGMA journal_mode={journal}"), [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode.to_lowercase(), journal.to_lowercase());
    conn.execute_batch(DECK_SCHEMA).unwrap();
    conn.execute(
        "INSERT INTO metadata(key, value) VALUES ('schema_version', '13')",
        [],
    )
    .unwrap();
    for (path, name, expanded, order) in [
        ("my-sessions", "My Sessions", 1, 0),
        ("play", "Play", 1, 3),
        ("work", "Work", 1, 1),
        ("work/api", "API", 0, 2),
    ] {
        conn.execute(
            "INSERT INTO groups(path, name, expanded, sort_order) VALUES (?1, ?2, ?3, ?4)",
            params![path, name, expanded, order],
        )
        .unwrap();
    }
    for i in fixture_instances() {
        let path = if i.dir.is_empty() {
            env.work.join("does-not-exist")
        } else {
            env.work.join(i.dir)
        };
        let tool_data = match i.conv {
            Some(c) => format!(
                r#"{{"claude_session_id":"{c}","claude_detected_at":{},"last_activity_at":{},"tool_options":{{"tool":"claude","options":{{"session_mode":"new"}}}}}}"#,
                i.created,
                i.created + 500
            ),
            None => "{}".into(),
        };
        conn.execute(
            "INSERT INTO instances(id, title, project_path, group_path, tool, account, \
             parent_session_id, archived_at, tool_data, created_at, last_accessed, status, tmux_session) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 'idle', 'agentdeck_x')",
            params![
                i.id,
                i.title,
                path.to_string_lossy(),
                i.group,
                i.tool,
                i.account,
                i.parent,
                i.archived_at,
                tool_data,
                i.created,
                i.created + 60
            ],
        )
        .unwrap();
    }
    // "other" has its conversation id only in session_links
    conn.execute(
        "INSERT INTO session_links VALUES ('ffff6666-1700000006', 'claude', ?1, '', 1, 1, 2)",
        [U_OTHER],
    )
    .unwrap();
    let config = dir.join("config.toml");
    std::fs::write(
        &config,
        "default_tool = \"claude\"\n[claude]\ndangerous_mode = false\n\
         [profiles.personal.claude]\nconfig_dir = \"~/.claude\"\n\
         [profiles.work.claude]\nconfig_dir = \"~/.claude-work\"\n",
    )
    .unwrap();
    // Claude transcripts: api and other under ~/.claude, worker under the
    // (not yet configured) work account.
    let home = env.root.path().join("home");
    for (cfg, conv) in [
        (".claude", U_API),
        (".claude", U_OTHER),
        (".claude-work", U_WORKER),
    ] {
        let p = home.join(cfg).join("projects/-some-project");
        std::fs::create_dir_all(&p).unwrap();
        let file = p.join(format!("{conv}.jsonl"));
        std::fs::write(&file, "{}\n").unwrap();
        // last written by agent-deck an hour ago (a transcript written
        // moments ago is taken as open elsewhere and not resumed)
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(3600))
            .unwrap();
    }
    Deck {
        dir,
        db,
        config,
        _conn: conn,
    }
}

fn hash_file(p: &Path) -> Option<Vec<u8>> {
    std::fs::read(p).ok()
}

fn import_args<'a>(deck: &'a Deck, extra: &[&'a str]) -> Vec<String> {
    let mut a = vec![
        "import".to_string(),
        "agent-deck".to_string(),
        "--from".to_string(),
        deck.dir.to_string_lossy().into_owned(),
        "--deck-config".to_string(),
        deck.config.to_string_lossy().into_owned(),
    ];
    a.extend(extra.iter().map(|s| s.to_string()));
    a
}

fn import_json(env: &Env, deck: &Deck, extra: &[&str]) -> Value {
    let args = import_args(deck, extra);
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    env.json(&refs)
}

fn entry<'a>(report: &'a Value, source_id: &str) -> &'a Value {
    report["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["source_id"] == source_id)
        .unwrap_or_else(|| panic!("no entry for {source_id}"))
}

const SWARM_ACCOUNTS: &str = "[accounts.personal]\nclaude_config_dir = \"~/.claude\"\n";

#[test]
fn dry_run_writes_nothing_and_reports_the_plan() {
    let env = Env::with_config(SWARM_ACCOUNTS);
    let deck = build_deck(&env, "wal");
    let wal = PathBuf::from(format!("{}-wal", deck.db.display()));
    let before = (hash_file(&deck.db), hash_file(&wal));
    assert!(before.1.is_some(), "fixture WAL should be in use");

    let r = import_json(&env, &deck, &["--dry-run"]);
    assert_eq!(r["dry_run"], true);
    assert_eq!(r["source_schema"], "13");
    let s = &r["summary"];
    assert_eq!(s["total"], 11);
    assert_eq!(s["imported"], 8, "{r:#}");
    assert_eq!(s["skipped"], 3, "{r:#}");
    assert_eq!(s["renamed"], 0, "{r:#}");
    // a title is only taken within its group: every "shell" stays "shell"
    for id in [
        "cccc3333-1700000003",
        "dddd4444-1700000004",
        "eeee5555-1700000005",
    ] {
        assert_eq!(entry(&r, id)["title"], "shell", "{id}");
    }
    assert_eq!(
        entry(&r, "abab7777-1700000007")["reason"],
        "archived in agent-deck (use --include-archived)"
    );
    assert!(
        r["accounts_toml"]
            .as_str()
            .unwrap()
            .contains("[accounts.work]\nclaude_config_dir = \"~/.claude-work\"")
    );
    // nothing was written: no agent-swarm store, agent-deck files untouched
    assert!(!env.data_dir().join("agent-swarm.db").exists());
    assert_eq!((hash_file(&deck.db), hash_file(&wal)), before);

    // the text report says so too
    let args = import_args(&deck, &["--dry-run"]);
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let text = env.run(&refs);
    assert!(text.contains("dry run: nothing was written"), "{text}");
    assert!(text.contains("would import"), "{text}");
    assert!(!env.data_dir().join("agent-swarm.db").exists());
}

#[test]
fn import_maps_sessions_and_is_idempotent() {
    let env = Env::with_config(SWARM_ACCOUNTS);
    let deck = build_deck(&env, "wal");
    let wal = PathBuf::from(format!("{}-wal", deck.db.display()));
    let before = (hash_file(&deck.db), hash_file(&wal));

    let r = import_json(&env, &deck, &[]);
    assert_eq!(r["summary"]["imported"], 8, "{r:#}");
    assert_eq!(r["summary"]["skipped"], 3, "{r:#}");
    assert_eq!(
        (hash_file(&deck.db), hash_file(&wal)),
        before,
        "agent-deck's db was modified"
    );

    let skipped = |id: &str| entry(&r, id)["reason"].as_str().unwrap().to_string();
    assert!(skipped("acac8888-1700000008").contains("tool 'gemini'"));
    assert!(skipped("adad9999-1700000009").contains("does not exist"));

    // titles are agent-deck's: unique per group, so the three "shell"s
    // (in Work, Play and ungrouped) keep theirs
    let list = env.json(&["list", "--no-refresh"]);
    let in_group = |g: Option<&str>, t: &str| -> Value {
        list.as_array()
            .unwrap()
            .iter()
            .find(|s| s["title"] == t && s["group"].as_str() == g)
            .cloned()
            .unwrap_or_else(|| panic!("no session titled {t} in {g:?}: {list:#}"))
    };
    let by_title = |t: &str| in_group(None, t);
    let mut tmux = std::collections::HashSet::new();
    for (g, t) in [
        (Some("Work/API"), "api"),
        (Some("Work/API"), "worker"),
        (Some("Work"), "shell"),
        (Some("Play"), "shell"),
        (None, "shell"),
        (Some("Play"), "other"),
        (None, "misc"),
        (None, "orphan-kid"),
    ] {
        let s = in_group(g, t);
        assert_eq!(s["status"], "stopped", "{s:#}");
        assert_eq!(s["status_detail"], "imported from agent-deck");
        assert_eq!(s["launch_gen"], 0);
        assert!(s["tmux_session"].as_str().unwrap().starts_with("as-"));
        assert!(tmux.insert(s["tmux_session"].clone()), "{s:#}");
    }
    // an empty agent-deck title falls back to the directory name
    assert_eq!(by_title("misc")["tool"], "shell");
    assert_eq!(list.as_array().unwrap().len(), 8);

    let api = in_group(Some("Work/API"), "api");
    assert_eq!(api["tool"], "claude");
    assert_eq!(api["group"], "Work/API");
    assert_eq!(api["account"], "personal");
    assert_eq!(api["tool_session_id"], U_API);
    assert_eq!(api["tool_resumable"], true);
    assert_eq!(api["created_at"], 1_700_000_001_000i64);
    assert_eq!(api["last_activity_at"], 1_700_000_501_000i64);
    assert_eq!(
        api["path"],
        env.work.join("api-dir").to_string_lossy().as_ref()
    );

    let worker = in_group(Some("Work/API"), "worker");
    assert_eq!(worker["parent_id"], api["id"]);
    // account "work" is not configured: no account, transcript not found
    assert_eq!(worker["account"], Value::Null);
    assert_eq!(worker["tool_session_id"], U_WORKER);
    assert_eq!(worker["tool_resumable"], false);
    assert!(
        r["warnings"][0]
            .as_str()
            .unwrap()
            .contains("account 'work'")
    );

    // conversation id from session_links
    assert_eq!(in_group(Some("Play"), "other")["tool_session_id"], U_OTHER);
    assert_eq!(in_group(Some("Play"), "other")["tool_resumable"], true);
    // parent was skipped (unknown tool): imported without a parent
    assert_eq!(by_title("orphan-kid")["parent_id"], Value::Null);
    assert!(
        entry(&r, "afaf1111-1700000011")["notes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n.as_str().unwrap().contains("not imported"))
    );
    let shown = env.show("Play/shell");
    assert_eq!(shown["imported_from"], "agent-deck:dddd4444-1700000004");
    assert_eq!(shown["group"], "Play");
    assert_eq!(
        env.show("/shell")["imported_from"],
        "agent-deck:eeee5555-1700000005"
    );
    let err = env.run_fail(&["session", "show", "shell"]);
    assert!(err.contains("'shell' is ambiguous"), "{err}");
    for q in ["  Work/shell", "  Play/shell", "  /shell"] {
        assert!(err.contains(q), "{q}: {err}");
    }

    // groups in agent-deck's order; the collapsed one stays collapsed; the
    // empty agent-deck group is not created
    let groups = env.json(&["group", "list"]);
    let names: Vec<&str> = groups
        .as_array()
        .unwrap()
        .iter()
        .map(|g| g["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["Work", "Work/API", "Play"]);
    assert_eq!(groups[1]["collapsed"], true);

    // re-running changes nothing
    let again = import_json(&env, &deck, &[]);
    assert_eq!(again["summary"]["imported"], 0, "{again:#}");
    assert_eq!(again["summary"]["unchanged"], 8, "{again:#}");
    assert_eq!(
        env.json(&["list", "--no-refresh"])
            .as_array()
            .unwrap()
            .len(),
        8
    );

    // archived sessions on request; they stay archived. Its title is taken
    // in its own group (Play has an older "other"): suffixed.
    let arch = import_json(&env, &deck, &["--include-archived"]);
    assert_eq!(arch["summary"]["imported"], 1, "{arch:#}");
    assert_eq!(entry(&arch, "abab7777-1700000007")["title"], "other-abab");
    assert!(
        entry(&arch, "abab7777-1700000007")["notes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n == "title 'other' is taken in its group; imported as 'other-abab'"),
        "{arch:#}"
    );
    assert_eq!(
        env.json(&["list", "--no-refresh"])
            .as_array()
            .unwrap()
            .len(),
        8
    );
    let archived = env.json(&["list", "--no-refresh", "--archived"]);
    assert_eq!(archived.as_array().unwrap().len(), 1);
    assert_eq!(archived[0]["title"], "other-abab");

    // configuring the missing account and re-running refreshes the worker
    let cfg = env.root.path().join("config/config.toml");
    let mut text = std::fs::read_to_string(&cfg).unwrap();
    text.push_str("\n[accounts.work]\nclaude_config_dir = \"~/.claude-work\"\n");
    std::fs::write(&cfg, text).unwrap();
    let refreshed = import_json(&env, &deck, &[]);
    let w = entry(&refreshed, "bbbb2222-1700000002");
    assert_eq!(w["action"], "updated", "{w:#}");
    let worker = env.show("Work/API/worker");
    assert_eq!(worker["account"], "work");
    assert_eq!(worker["tool_resumable"], true);
    assert_eq!(refreshed["summary"]["imported"], 0);
    assert_eq!(
        env.json(&["list", "--no-refresh", "--all"])
            .as_array()
            .unwrap()
            .len(),
        9
    );
}

#[test]
fn locked_source_database_fails_cleanly() {
    let env = Env::with_config(SWARM_ACCOUNTS);
    let deck = build_deck(&env, "delete");
    // another process holds an exclusive lock (like agent-deck migrating)
    let locker = Connection::open(&deck.db).unwrap();
    locker.execute_batch("BEGIN EXCLUSIVE;").unwrap();
    let args = import_args(&deck, &["--busy-timeout-ms", "200"]);
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let err = env.run_fail(&refs);
    assert!(err.contains("locked"), "{err}");
    assert!(err.contains("nothing was imported"), "{err}");
    locker.execute_batch("ROLLBACK;").unwrap();
    assert!(
        env.json(&["list", "--no-refresh"])
            .as_array()
            .unwrap()
            .is_empty()
    );
    // once the lock is gone it works
    let r = import_json(&env, &deck, &[]);
    assert_eq!(r["summary"]["imported"], 8);
}

#[test]
fn missing_source_is_a_clear_error_and_accounts_only_prints_toml() {
    let env = Env::new();
    let missing = env.root.path().join("no-deck");
    let err = env.run_fail(&["import", "agent-deck", "--from", &missing.to_string_lossy()]);
    assert!(err.contains("agent-deck database not found"), "{err}");

    let deck = build_deck(&env, "wal");
    let args = import_args(&deck, &["--accounts-only"]);
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = env.run(&refs);
    assert!(
        out.contains("[accounts.personal]\nclaude_config_dir = \"~/.claude\""),
        "{out}"
    );
    assert!(out.contains("[accounts.work]"), "{out}");
    // accounts-only never touches agent-swarm's store
    assert!(!env.data_dir().join("agent-swarm.db").exists());
}

#[test]
fn imported_claude_session_resumes_its_conversation_but_never_twice() {
    let env = Env::with_config(SWARM_ACCOUNTS);
    let deck = build_deck(&env, "wal");
    import_json(&env, &deck, &[]);
    let api = env.show("api");
    let id = api["id"].as_str().unwrap().to_string();

    // the same conversation open elsewhere (e.g. still running in agent-deck)
    let mut holder = Command::new("sh")
        .args(["-c", "sleep 30; exit 0", "claude", "--resume", U_API])
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(200));
    let err = env.run_fail(&["session", "start", "api"]);
    let _ = holder.kill();
    let _ = holder.wait();
    assert!(err.contains("already open in another process"), "{err}");
    assert!(err.contains(&holder.id().to_string()), "{err}");
    assert_eq!(env.show("api")["status"], "stopped");

    env.run(&["session", "start", "api"]);
    let deadline = std::time::Instant::now() + secs(15);
    loop {
        let s = env.show("api");
        if s["status"] == "idle" && s["status_detail"] == "resume" {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "did not resume: {s:#}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    let args = env.fake_args(&id);
    assert_eq!(args[0], "--resume");
    assert_eq!(args[1], U_API);
    // a restart of our own session is not blocked by its previous process
    env.run(&["session", "restart", "api"]);
    assert_eq!(env.fake_args(&id)[1], U_API);
    env.run(&["session", "stop", "api"]);

    // a session whose transcript was not found starts a new conversation
    env.run(&["session", "start", "worker"]);
    let wid = env.show("worker")["id"].as_str().unwrap().to_string();
    let deadline = std::time::Instant::now() + secs(15);
    while !env.data_dir().join(format!("fake-args-{wid}")).exists() {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(100));
    }
    let args = env.fake_args(&wid);
    assert_eq!(args[0], "--session-id");
    assert_ne!(args[1], U_WORKER);
}

/// An imported Claude session forks like any other: from the conversation
/// id agent-deck had, with its account and group; the source stays as
/// imported (never started). One whose transcript was not found (its
/// account is missing) has nothing to fork.
#[test]
fn an_imported_session_forks_like_any_other() {
    let env = Env::with_config(SWARM_ACCOUNTS);
    let deck = build_deck(&env, "wal");
    import_json(&env, &deck, &[]);
    let api = env.show("api");
    assert_eq!(api["tool_resumable"], true);
    let fork = env.json(&["session", "fork", "api"]);
    let fid = fork["id"].as_str().unwrap().to_string();
    assert_eq!(fork["title"], "api-fork");
    assert_eq!(fork["group"], api["group"]);
    assert_eq!(fork["account"], "personal");
    assert_eq!(fork["fork_from"], U_API);
    let deadline = std::time::Instant::now() + secs(15);
    loop {
        let s = env.show(&fid);
        if s["fork_from"].is_null() && s["tool_session_id"].is_string() {
            assert_ne!(s["tool_session_id"], U_API);
            break;
        }
        assert!(std::time::Instant::now() < deadline, "{s:#}");
        std::thread::sleep(Duration::from_millis(100));
    }
    let args = env.fake_args(&fid);
    assert_eq!(args[..3], ["--resume", U_API, "--fork-session"]);
    let api = env.show(api["id"].as_str().unwrap());
    assert_eq!(api["tool_session_id"], U_API);
    assert_eq!(api["launch_gen"], 0);
    assert!(env.show(&fid)["imported_from"].is_null());
    let err = env.run_fail(&["session", "fork", "worker"]);
    assert!(err.contains("no Claude conversation to fork yet"), "{err}");
}

/// Earlier versions kept titles globally unique and suffixed duplicates
/// (`shell-dddd`, or 8 characters of the id when 4 were taken too). A
/// re-import renames those back to agent-deck's title when it is free in
/// the session's group (the oldest first), also a started session (whose
/// tmux session stays); a title the user chose is never touched.
#[test]
fn reimport_renames_old_suffixed_titles_back_and_leaves_user_titles_alone() {
    let env = Env::with_config(SWARM_ACCOUNTS);
    let deck = build_deck(&env, "wal");
    let first = import_json(&env, &deck, &["--include-archived"]);
    assert_eq!(first["summary"]["imported"], 9, "{first:#}");
    assert_eq!(env.show("other-abab")["group"], "Play");
    // what the old importer left: suffixed titles (4 and 8 characters)
    env.run(&["rename", "Play/shell", "shell-dddd"]);
    env.run(&["rename", "/shell", "shell-eeee5555"]);
    env.run(&["rename", "Play/other", "other-ffff"]);
    // titles the user chose
    env.run(&["rename", "api", "my-api"]);
    env.run(&["rename", "Work/shell", "shell-cccc-mine"]);
    // a suffixed one whose agent-deck title is taken in its group now
    env.run(&["rename", "worker", "worker-bbbb"]);
    let work = env.work.to_string_lossy().into_owned();
    env.run(&["add", &work, "-t", "worker", "-g", "Work/API"]);
    // a running session is renamed too, and keeps its tmux session
    let id = env.show("shell-dddd")["id"].as_str().unwrap().to_string();
    env.run(&["session", "start", &id]);
    env.wait_status("shell-dddd", "idle", secs(10));
    let before = env.show(&id);
    let tmux = before["tmux_session"].as_str().unwrap().to_string();
    let titles = |env: &Env| -> Vec<(Value, Value)> {
        let mut v: Vec<(Value, Value)> = env
            .json(&["list", "--no-refresh", "--all"])
            .as_array()
            .unwrap()
            .iter()
            .map(|s| (s["group"].clone(), s["title"].clone()))
            .collect();
        v.sort_by_key(|(g, t)| format!("{g}/{t}"));
        v
    };
    let titles_before = titles(&env);

    // a dry run reports the renames and changes nothing
    let dry = import_json(&env, &deck, &["--dry-run", "--include-archived"]);
    assert_eq!(dry["summary"]["renamed"], 3, "{dry:#}");
    let args = import_args(&deck, &["--dry-run", "--include-archived"]);
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let text = env.run(&refs);
    assert!(
        text.contains("would rename 3 earlier import(s) back to their agent-deck title:"),
        "{text}"
    );
    for line in [
        "  shell-dddd -> shell\n",
        "  shell-eeee5555 -> shell\n",
        "  other-ffff -> other\n",
    ] {
        assert!(text.contains(line), "{line}: {text}");
    }
    assert_eq!(titles(&env), titles_before);

    let r = import_json(&env, &deck, &["--include-archived"]);
    let s = &r["summary"];
    assert_eq!(
        (&s["imported"], &s["renamed"], &s["skipped"]),
        (&Value::from(0), &Value::from(3), &Value::from(2)),
        "{r:#}"
    );
    let d = entry(&r, "dddd4444-1700000004");
    assert_eq!(
        (&d["title"], &d["renamed_from"]),
        (&"shell".into(), &"shell-dddd".into())
    );
    assert_eq!(d["action"], "updated");
    assert_eq!(
        d["reason"],
        "already imported and started in agent-swarm since; only its title was changed"
    );
    let e = entry(&r, "eeee5555-1700000005");
    assert_eq!(
        (&e["title"], &e["renamed_from"]),
        (&"shell".into(), &"shell-eeee5555".into())
    );
    // two want "other" in Play: the older agent-deck session gets it
    let f = entry(&r, "ffff6666-1700000006");
    assert_eq!(
        (&f["title"], &f["renamed_from"]),
        (&"other".into(), &"other-ffff".into())
    );
    let ab = entry(&r, "abab7777-1700000007");
    assert_eq!(
        (&ab["title"], &ab["renamed_from"]),
        (&"other-abab".into(), &Value::Null)
    );
    assert!(
        ab["notes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n == "agent-deck's title 'other' is taken in its group; kept 'other-abab'"),
        "{ab:#}"
    );
    let w = entry(&r, "bbbb2222-1700000002");
    assert_eq!(
        (&w["title"], &w["renamed_from"]),
        (&"worker-bbbb".into(), &Value::Null)
    );
    assert!(
        w["notes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n == "agent-deck's title 'worker' is taken in its group; kept 'worker-bbbb'"),
        "{w:#}"
    );
    // the user's own titles are left alone
    for (src, title) in [
        ("aaaa1111-1700000001", "my-api"),
        ("cccc3333-1700000003", "shell-cccc-mine"),
    ] {
        let x = entry(&r, src);
        assert_eq!(
            (&x["title"], &x["renamed_from"]),
            (&title.into(), &Value::Null)
        );
        assert_eq!(
            env.show(title)["imported_from"],
            format!("agent-deck:{src}")
        );
    }
    // the running one: same session, same tmux session, still running
    let after = env.show("Play/shell");
    assert_eq!(after["id"], before["id"]);
    assert_eq!(after["tmux_session"], tmux.as_str());
    assert_eq!(after["status"], "idle");
    assert!(env.tmux_has(&tmux));
    assert_eq!(env.db().count_events(&id, "import-rename").unwrap(), 1);
    assert_eq!(
        env.show("/shell")["imported_from"],
        "agent-deck:eeee5555-1700000005"
    );
    assert_eq!(
        env.show("Play/other")["imported_from"],
        "agent-deck:ffff6666-1700000006"
    );
    assert_eq!(
        env.json(&["list", "--no-refresh", "--all"])
            .as_array()
            .unwrap()
            .len(),
        10
    );

    // running it again renames nothing
    let again = import_json(&env, &deck, &["--include-archived"]);
    assert_eq!(again["summary"]["renamed"], 0, "{again:#}");
    assert_eq!(again["summary"]["imported"], 0, "{again:#}");
    let settled = titles(&env);
    import_json(&env, &deck, &["--include-archived"]);
    assert_eq!(titles(&env), settled);
    env.run(&["session", "stop", &id]);
}
