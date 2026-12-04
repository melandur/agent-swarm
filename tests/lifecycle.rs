//! Death records, recovery after a server exit, and where the tmux server
//! runs (systemd scope vs. direct). Everything uses the private test socket
//! and private dirs of `common::Env`; transient systemd units are only
//! created for that private socket and disappear with its server.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::time::{Duration, Instant};

use common::{Env, secs};
use serde_json::Value;

fn deaths(env: &Env, title: &str) -> Vec<Value> {
    env.show(title)["deaths"].as_array().unwrap().clone()
}

/// Poll until the session's newest death record exists.
fn wait_death(env: &Env, title: &str, n: usize) -> Value {
    let deadline = Instant::now() + secs(20);
    loop {
        env.run(&["list"]); // a status pass
        let d = deaths(env, title);
        if d.len() >= n {
            return d[0].clone();
        }
        assert!(
            Instant::now() < deadline,
            "no death record for {title}: {:#}",
            env.show(title)
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn cgroup_of(pid: u32) -> String {
    std::fs::read_to_string(format!("/proc/{pid}/cgroup"))
        .unwrap_or_default()
        .lines()
        .find_map(|l| l.strip_prefix("0::"))
        .unwrap_or("")
        .to_string()
}

fn systemd_usable() -> bool {
    agent_swarm::core::systemd::user_manager_available().is_ok()
}

#[test]
fn clean_failing_signalled_and_fast_exits_are_recorded() {
    let env = Env::with_config(
        "[tools.fast]\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"echo dying-now; exit 3\"]\n\
         [tools.sleeper]\ncommand = \"/bin/sleep\"\nargs = [\"600\"]\n",
    );
    let work = env.work.to_string_lossy().into_owned();
    for (t, tool) in [
        ("clean", "shell"),
        ("fail", "shell"),
        ("sig", "sleeper"),
        ("fast", "fast"),
    ] {
        env.run(&["add", &work, "-t", t, "-c", tool]);
    }
    env.run(&["session", "start", "clean"]);
    env.run(&["session", "start", "fail"]);
    env.run(&["session", "start", "sig"]);
    env.wait_status("clean", "idle", secs(10));
    env.wait_status("fail", "idle", secs(10));
    assert!(env.show("clean")["desired_running"].as_bool().unwrap());

    // a shell that exits 0 is stopped (clean), not error
    env.run(&["session", "send", "clean", "echo bye-clean; exit 0"]);
    let d = wait_death(&env, "clean", 1);
    assert_eq!(d["cause"], "clean_exit");
    assert_eq!(d["exit_status"], 0);
    assert!(d["tail"].as_str().unwrap().contains("bye-clean"), "{d:#}");
    let s = env.show("clean");
    assert_eq!(s["status"], "stopped");
    assert_eq!(s["status_detail"], "process exited cleanly");
    assert_eq!(s["desired_running"], false, "a clean exit is not revived");
    // the dead pane was reaped; its last lines are still readable
    assert!(!env.tmux_has(s["tmux_session"].as_str().unwrap()));
    let out = env.output(&["session", "output", "clean"]);
    assert!(String::from_utf8_lossy(&out.stdout).contains("bye-clean"));
    assert!(String::from_utf8_lossy(&out.stderr).contains("not running"));

    // non-zero exit
    env.run(&["session", "send", "fail", "echo bye-fail; exit 7"]);
    let d = wait_death(&env, "fail", 1);
    assert_eq!(d["cause"], "exit_code");
    assert_eq!(d["exit_status"], 7);
    let s = env.show("fail");
    assert_eq!(s["status"], "error");
    assert_eq!(s["status_detail"], "process exited with status 7");
    // A shell that exits by itself was closed by its user, whatever its
    // status (review finding 9; was `true`): not meant to be running.
    // Tools that fail stay meant to be running (tests/review_findings.rs).
    assert_eq!(s["desired_running"], false);

    // killed by a signal
    let name = env.show("sig")["tmux_session"]
        .as_str()
        .unwrap()
        .to_string();
    let pid: u32 = env.pane_format(&name, "#{pane_pid}").parse().unwrap();
    assert!(
        std::process::Command::new("kill")
            .args(["-9", &pid.to_string()])
            .status()
            .unwrap()
            .success()
    );
    let d = wait_death(&env, "sig", 1);
    assert_eq!(d["cause"], "signal");
    assert_eq!(d["exit_signal"], 9);
    assert!(
        env.show("sig")["status_detail"]
            .as_str()
            .unwrap()
            .contains("SIGKILL")
    );

    // dies right after starting: fast
    env.run(&["session", "start", "fast"]);
    let d = wait_death(&env, "fast", 1);
    assert_eq!(d["cause"], "exit_code");
    assert_eq!(d["fast"], true);
    assert!(d["uptime_ms"].as_i64().unwrap() < 15_000);
    assert!(d["tail"].as_str().unwrap().contains("dying-now"), "{d:#}");
    assert!(d["summary"].as_str().unwrap().ends_with("(fast)"), "{d:#}");

    // `list` explains why stopped/errored sessions are down
    let table = env.run(&["list"]);
    let row = |t: &str| {
        table
            .lines()
            .find(|l| l.split_whitespace().nth(1) == Some(t))
            .unwrap_or_else(|| panic!("{t} not in\n{table}"))
            .to_string()
    };
    assert!(table.lines().next().unwrap().contains("REASON"), "{table}");
    assert!(row("clean").contains("clean exit"), "{table}");
    assert!(row("fail").contains("exit 7"), "{table}");
    assert!(row("sig").contains("SIGKILL"), "{table}");
    assert!(row("fast").contains("exit 3, fast"), "{table}");
    // and `session show` prints the record with the last output
    let shown = env.run(&["session", "show", "fast"]);
    assert!(shown.contains("how its launches ended"), "{shown}");
    assert!(shown.contains("dying-now"), "{shown}");
    // each launch end is recorded once, however many passes run
    for _ in 0..3 {
        env.run(&["list"]);
    }
    assert_eq!(deaths(&env, "fail").len(), 1);
    // doctor groups them by cause
    let doc = env.json(&["doctor"]);
    let checks = doc["checks"].as_array().unwrap();
    let day = checks.iter().find(|c| c["name"] == "deaths 24h").unwrap();
    let msg = day["message"].as_str().unwrap();
    // (every launch in this test lives only seconds, so all are "fast")
    assert!(msg.contains("4 ended"), "{msg}");
    assert!(msg.contains("1 clean exit"), "{msg}");
    assert!(msg.contains("2 non-zero exit"), "{msg}");
    assert!(msg.contains("1 killed by a signal"), "{msg}");
    assert_eq!(day["level"], "warn", "{day:#}");
}

#[test]
fn server_killed_then_recover_restarts_each_once_and_resumes_claude() {
    let env = Env::new();
    let work = env.work.to_string_lossy().into_owned();
    env.run(&["add", &work, "-t", "sh-a"]);
    env.run(&["add", &work, "-t", "sh-b", "-g", "team"]);
    env.run(&["add", &work, "-t", "by-user"]);
    env.run(&[
        "launch",
        &work,
        "-t",
        "agent",
        "-c",
        "claude",
        "--message",
        "hi",
    ]);
    for t in ["sh-a", "sh-b", "by-user"] {
        env.run(&["session", "start", t]);
    }
    env.wait_status("sh-b", "idle", secs(10));
    env.wait_status("agent", "waiting", secs(15));
    let agent_id = env.show("agent")["id"].as_str().unwrap().to_string();
    let conv = env.fake_args(&agent_id)[1].clone();
    // explicitly stopped: not meant to run any more
    env.run(&["session", "stop", "by-user"]);
    assert_eq!(env.show("by-user")["desired_running"], false);

    assert!(env.tmux(&["kill-server"]).status.success());
    let list = env.json(&["list"]);
    for s in list.as_array().unwrap() {
        assert_eq!(s["status"], "stopped", "{s:#}");
    }
    for t in ["sh-a", "sh-b", "agent"] {
        let d = &deaths(&env, t)[0];
        assert_eq!(d["cause"], "server_gone", "{t}: {d:#}");
        assert_eq!(env.show(t)["status_detail"], "tmux server exited");
        assert_eq!(env.show(t)["desired_running"], true);
    }

    // dry run: lists, writes nothing
    let dry = env.json(&["recover", "--dry-run"]);
    let items = dry["items"].as_array().unwrap();
    let titles: Vec<&str> = items.iter().map(|i| i["title"].as_str().unwrap()).collect();
    assert_eq!(titles.len(), 3, "{dry:#}");
    for t in ["sh-a", "sh-b", "agent"] {
        assert!(titles.contains(&t), "{dry:#}");
    }
    assert!(items.iter().all(|i| i["outcome"] == "would_restart"));
    assert!(!env.tmux_has(env.show("sh-a")["tmux_session"].as_str().unwrap()));
    // group filter and a non-interactive run without --yes
    let g = env.json(&["recover", "--dry-run", "-g", "team"]);
    assert_eq!(g["items"].as_array().unwrap().len(), 1);
    let err = env.run_fail(&["recover"]);
    assert!(err.contains("--yes"), "{err}");

    let done = env.json(&["recover", "--yes", "--spacing", "0"]);
    let items = done["items"].as_array().unwrap();
    assert_eq!(items.len(), 3, "{done:#}");
    for i in items {
        assert_eq!(i["outcome"], "up", "{i:#}");
        assert!(
            i["previous_end"]
                .as_str()
                .unwrap()
                .starts_with("tmux server exited"),
            "{i:#}"
        );
    }
    for t in ["sh-a", "sh-b"] {
        assert!(env.tmux_has(env.show(t)["tmux_session"].as_str().unwrap()));
    }
    // the Claude conversation was resumed, not restarted
    let args = env.fake_args(&agent_id);
    assert_eq!(args[0], "--resume");
    assert_eq!(args[1], conv);
    // the stopped-by-user session stays stopped
    assert_eq!(env.show("by-user")["status"], "stopped");
    // a second run has nothing to do (no loop, no double start)
    let again = env.json(&["recover", "--yes", "--spacing", "0"]);
    assert!(again["items"].as_array().unwrap().is_empty(), "{again:#}");
    assert_eq!(env.show("sh-a")["launch_gen"], 2);
}

#[test]
fn a_session_that_dies_fast_twice_is_left_stopped() {
    let env = Env::with_config(
        "[tools.flaky]\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"echo flaky-start; exit 1\"]\n",
    );
    let work = env.work.to_string_lossy().into_owned();
    env.run(&["add", &work, "-t", "flaky", "-c", "flaky"]);
    env.run(&["session", "start", "flaky"]);
    let d = wait_death(&env, "flaky", 1);
    assert_eq!(d["fast"], true);
    assert_eq!(env.show("flaky")["desired_running"], true);

    // one attempt: it dies fast again, and that is the second time
    let o = env.output(&["--json", "recover", "--yes", "--spacing", "0"]);
    assert!(!o.status.success(), "a died restart is a failure");
    let r: Value = serde_json::from_slice(&o.stdout).unwrap();
    let it = &r["items"][0];
    assert_eq!(it["outcome"], "died", "{r:#}");
    assert!(
        it["detail"].as_str().unwrap().contains("twice in a row"),
        "{r:#}"
    );
    assert_eq!(deaths(&env, "flaky").len(), 2);
    let launch_gen = env.show("flaky")["launch_gen"].as_i64().unwrap();

    // from now on recover leaves it alone and says why
    let r = env.json(&["recover", "--yes", "--spacing", "0"]);
    let it = &r["items"][0];
    assert_eq!(it["outcome"], "skipped", "{r:#}");
    assert!(it["detail"].as_str().unwrap().contains("twice in a row"));
    assert_eq!(
        env.show("flaky")["launch_gen"].as_i64().unwrap(),
        launch_gen,
        "not started"
    );
    let dry = env.run(&["recover", "--dry-run"]);
    assert!(dry.contains("left stopped"), "{dry}");
    // an explicit start still works (the user decides)
    env.run(&["session", "start", "flaky"]);
}

#[test]
fn launch_as_scope_gives_the_server_its_own_scope() {
    if !systemd_usable() {
        eprintln!("skipped: systemd-run --user is not usable here");
        return;
    }
    let env = Env::new();
    env.set_tmux_option("launch_as = \"scope\"");
    let work = env.work.to_string_lossy().into_owned();
    env.run(&["add", &work, "-t", "a"]);
    env.run(&["add", &work, "-t", "b"]);
    env.run(&["session", "start", "a"]);
    env.run(&["session", "start", "b"]);
    // the CLI that started the server has exited; the server lives on in
    // its own scope
    let pid = env.server_pid().expect("server running");
    let unit = format!("agent-swarm-tmux-{}.scope", env.socket);
    let cg = cgroup_of(pid);
    assert!(cg.ends_with(&format!("/{unit}")), "{cg}");
    let pref = std::process::Command::new("systemctl")
        .args([
            "--user",
            "show",
            "-p",
            "ManagedOOMPreference",
            "--value",
            &unit,
        ])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&pref.stdout).trim(), "avoid");
    // panes still get scopes of their own (tmux moves them asynchronously)
    let name = env.show("a")["tmux_session"].as_str().unwrap().to_string();
    let pane: u32 = env.pane_format(&name, "#{pane_pid}").parse().unwrap();
    let deadline = Instant::now() + secs(5);
    while cgroup_of(pane) == cg && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_ne!(
        cgroup_of(pane),
        cg,
        "the pane must not share the server's cgroup"
    );
    // the launch facts name both units
    std::thread::sleep(Duration::from_millis(2_100));
    env.run(&["list"]);
    let s = env.show("a");
    assert_eq!(s["launch_server_unit"], unit.as_str());
    assert!(
        s["launch_unit"]
            .as_str()
            .unwrap()
            .starts_with("tmux-spawn-"),
        "{s:#}"
    );
    // doctor reports the cgroup and the preference
    let doc = env.json(&["doctor"]);
    let checks = doc["checks"].as_array().unwrap();
    let c = checks
        .iter()
        .find(|c| c["name"] == "server cgroup")
        .unwrap();
    assert_eq!(c["level"], "ok", "{c:#}");
    assert!(c["message"].as_str().unwrap().contains(&unit), "{c:#}");
    assert!(
        c["message"]
            .as_str()
            .unwrap()
            .contains("ManagedOOMPreference=avoid")
    );
    let panes = checks.iter().find(|c| c["name"] == "pane scopes").unwrap();
    assert!(
        panes["message"].as_str().unwrap().contains("0 sharing"),
        "{panes:#}"
    );
    // the scope goes away with the server
    assert!(env.tmux(&["kill-server"]).status.success());
    let deadline = Instant::now() + secs(10);
    loop {
        let o = std::process::Command::new("systemctl")
            .args(["--user", "show", "-p", "LoadState", "--value", &unit])
            .output()
            .unwrap();
        if String::from_utf8_lossy(&o.stdout).trim() == "not-found" {
            break;
        }
        assert!(Instant::now() < deadline, "scope {unit} was not collected");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn launch_as_direct_inherits_the_callers_cgroup() {
    let env = Env::new();
    env.set_tmux_option("launch_as = \"direct\"");
    let work = env.work.to_string_lossy().into_owned();
    env.run(&["add", &work, "-t", "a"]);
    env.run(&["session", "start", "a"]);
    let pid = env.server_pid().expect("server running");
    // the CLI ran as a child of this test process, in its cgroup
    assert_eq!(cgroup_of(pid), cgroup_of(std::process::id()));
    let doc = env.json(&["doctor"]);
    let checks = doc["checks"].as_array().unwrap();
    let l = checks
        .iter()
        .find(|c| c["name"] == "server launch")
        .unwrap();
    assert!(l["message"].as_str().unwrap().contains("direct"), "{l:#}");
}

#[test]
fn protect_panes_asks_oomd_to_avoid_each_pane() {
    if !systemd_usable() || agent_swarm::core::util::which("getfattr").is_none() {
        eprintln!("skipped: needs systemd-run --user and getfattr");
        return;
    }
    let env = Env::new();
    env.set_tmux_option("protect_panes = true");
    let work = env.work.to_string_lossy().into_owned();
    env.run(&["add", &work, "-t", "p"]);
    env.run(&["session", "start", "p"]);
    let s = env.show("p");
    let unit = s["launch_unit"].as_str().unwrap().to_string();
    assert!(
        unit.starts_with("tmux-spawn-") && unit.ends_with(".scope"),
        "{s:#}"
    );
    let pref = std::process::Command::new("systemctl")
        .args([
            "--user",
            "show",
            "-p",
            "ManagedOOMPreference",
            "--value",
            &unit,
        ])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&pref.stdout).trim(), "avoid");
    // the xattr systemd-oomd actually reads is set
    let name = s["tmux_session"].as_str().unwrap().to_string();
    let pane: u32 = env.pane_format(&name, "#{pane_pid}").parse().unwrap();
    let cg = format!("/sys/fs/cgroup{}", cgroup_of(pane));
    let x = std::process::Command::new("getfattr")
        .args(["-n", "user.oomd_avoid", "--only-values", &cg])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&x.stdout).trim(), "1", "{cg}");
    // runtime drop-ins go away with the pane's scope
    let dropins = std::process::Command::new("systemctl")
        .args(["--user", "show", "-p", "DropInPaths", "--value", &unit])
        .output()
        .unwrap();
    let dropins = String::from_utf8_lossy(&dropins.stdout).trim().to_string();
    assert!(dropins.contains("ManagedOOMPreference"), "{dropins}");
    env.run(&["session", "stop", "p"]);
    let deadline = Instant::now() + secs(10);
    while dropins
        .split_whitespace()
        .any(|p| std::path::Path::new(p).exists())
    {
        assert!(Instant::now() < deadline, "drop-ins left behind: {dropins}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The previous release's schema (v2), for an upgrade through the binary.
const V2_SCHEMA: &str = r#"
CREATE TABLE groups (name TEXT PRIMARY KEY, sort_order INTEGER NOT NULL DEFAULT 0,
  collapsed INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL);
CREATE TABLE sessions (id TEXT PRIMARY KEY, title TEXT NOT NULL, path TEXT NOT NULL,
  group_name TEXT REFERENCES groups(name) ON UPDATE CASCADE ON DELETE SET NULL,
  tool TEXT NOT NULL, account TEXT, status TEXT NOT NULL, status_source TEXT NOT NULL,
  status_detail TEXT, status_updated_at INTEGER NOT NULL, status_rev INTEGER NOT NULL DEFAULT 0,
  tmux_session TEXT NOT NULL UNIQUE, tool_session_id TEXT, tool_resumable INTEGER NOT NULL DEFAULT 0,
  parent_id TEXT REFERENCES sessions(id) ON DELETE SET NULL, created_at INTEGER NOT NULL,
  last_activity_at INTEGER, archived_at INTEGER, launch_gen INTEGER NOT NULL DEFAULT 0);
CREATE INDEX sessions_parent ON sessions(parent_id);
CREATE INDEX sessions_group ON sessions(group_name);
CREATE TABLE inbox (id INTEGER PRIMARY KEY AUTOINCREMENT,
  session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE, from_session_id TEXT,
  kind TEXT NOT NULL, body TEXT NOT NULL, created_at INTEGER NOT NULL);
CREATE INDEX inbox_session ON inbox(session_id, id);
CREATE TABLE events (id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT, kind TEXT NOT NULL,
  detail TEXT, created_at INTEGER NOT NULL);
CREATE INDEX events_session ON events(session_id, id);
CREATE TABLE metrics (name TEXT PRIMARY KEY, count INTEGER NOT NULL, total_us INTEGER NOT NULL,
  max_us INTEGER NOT NULL, last_us INTEGER NOT NULL, ewma_us REAL NOT NULL, updated_at INTEGER NOT NULL);
CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE UNIQUE INDEX sessions_title ON sessions(title);
ALTER TABLE sessions ADD COLUMN imported_from TEXT;
CREATE UNIQUE INDEX sessions_imported_from ON sessions(imported_from) WHERE imported_from IS NOT NULL;
ALTER TABLE inbox ADD COLUMN notice TEXT;
ALTER TABLE inbox ADD COLUMN woke_at INTEGER;
PRAGMA user_version = 2;
"#;

#[test]
fn a_v2_database_is_read_by_doctor_and_upgraded_by_the_next_command() {
    let env = Env::new();
    let db = env.data_dir().join("agent-swarm.db");
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(V2_SCHEMA).unwrap();
        let work = env.work.to_string_lossy().into_owned();
        for (id, title, status) in [
            ("11111111-0000-4000-8000-000000000001", "was-idle", "idle"),
            (
                "22222222-0000-4000-8000-000000000002",
                "was-stopped",
                "stopped",
            ),
        ] {
            conn.execute(
                "INSERT INTO sessions (id, title, path, tool, status, status_source, \
                 status_updated_at, tmux_session, created_at, launch_gen, imported_from) \
                 VALUES (?1, ?2, ?3, 'shell', ?4, 'tmux', 1, 'as-' || substr(?1, 1, 8), 1, 2, \
                 'agent-deck:' || ?2)",
                rusqlite::params![id, title, work, status],
            )
            .unwrap();
        }
    }
    let version = || -> i64 {
        rusqlite::Connection::open(&db)
            .unwrap()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap()
    };
    // doctor is read-only: it reads v2 and does not migrate
    let doc = env.json(&["doctor"]);
    let checks = doc["checks"].as_array().unwrap();
    let d = checks.iter().find(|c| c["name"] == "database").unwrap();
    assert!(
        d["message"].as_str().unwrap().contains("schema v2"),
        "{d:#}"
    );
    assert!(checks.iter().any(|c| c["name"] == "deaths"));
    assert_eq!(version(), 2);
    // the dry status pass sees the idle session's launch end coming
    let sp = checks.iter().find(|c| c["name"] == "status pass").unwrap();
    assert!(
        sp["message"].as_str().unwrap().contains("1 pending"),
        "{sp:#}"
    );
    // any other command migrates, keeping every row
    let list = env.json(&["list"]);
    assert_eq!(version(), agent_swarm::core::db::SCHEMA_VERSION); // v2 -> current (v5)
    assert_eq!(list.as_array().unwrap().len(), 2);
    let idle = env.show("was-idle");
    assert_eq!(idle["status"], "stopped");
    assert_eq!(
        idle["desired_running"], true,
        "it was live before the upgrade"
    );
    assert_eq!(idle["imported_from"], "agent-deck:was-idle");
    assert_eq!(env.show("was-stopped")["desired_running"], false);
    let r = env.json(&["recover", "--dry-run"]);
    let titles: Vec<&str> = r["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["title"].as_str().unwrap())
        .collect();
    assert_eq!(titles, vec!["was-idle"]);
}

/// The server's only session died: `session start` reaps the dead pane,
/// which ends the server (`exit-empty`); the new server must again get its
/// own scope instead of inheriting the caller's cgroup.
#[test]
fn restarting_the_only_dead_session_keeps_the_server_in_its_scope() {
    if !systemd_usable() {
        eprintln!("skipped: systemd-run --user is not usable here");
        return;
    }
    let env = Env::new();
    env.set_tmux_option("launch_as = \"scope\"");
    let work = env.work.to_string_lossy().into_owned();
    env.run(&["add", &work, "-t", "solo"]);
    env.run(&["session", "start", "solo"]);
    env.wait_status("solo", "idle", secs(10));
    let first = env.server_pid().unwrap();
    // dies with a failure: the dead pane keeps the server alive
    let name = env.show("solo")["tmux_session"]
        .as_str()
        .unwrap()
        .to_string();
    env.tmux(&["send-keys", "-t", &format!("={name}:"), "exit 4", "Enter"]);
    let deadline = Instant::now() + secs(10);
    while env.pane_format(&name, "#{pane_dead}") != "1" {
        assert!(Instant::now() < deadline, "pane did not die");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(env.server_pid(), Some(first));
    // start records the death, reaps the pane (the server exits), starts anew
    env.run(&["session", "start", "solo"]);
    assert_eq!(deaths(&env, "solo")[0]["exit_status"], 4);
    let second = env.server_pid().unwrap();
    assert_ne!(second, first, "a new server");
    let cg = cgroup_of(second);
    assert!(
        cg.contains("/agent-swarm-tmux-"),
        "server outside its scope: {cg}"
    );
}

/// Titles are unique per group only: two sessions titled `shell` in two
/// groups start side by side, each in its own tmux session (named after
/// its id, never its title) with its own runtime files, and are addressed
/// as `group/title`; the bare title is ambiguous and starts nothing.
#[test]
fn same_titled_sessions_in_two_groups_run_side_by_side() {
    let env = Env::new();
    let work = env.work.to_string_lossy().into_owned();
    let mut ids = Vec::new();
    for g in ["alpha", "beta"] {
        let s = env.json(&["add", &work, "-t", "shell", "-g", g, "-c", "claude"]);
        ids.push(s["id"].as_str().unwrap().to_string());
    }
    let err = env.run_fail(&["session", "start", "shell"]);
    assert!(err.contains("'shell' is ambiguous"), "{err}");
    assert!(
        err.contains(&format!("  {}  alpha/shell", &ids[0][..8]))
            && err.contains(&format!("  {}  beta/shell", &ids[1][..8])),
        "{err}"
    );
    assert!(
        !env.tmux(&["list-sessions"]).status.success(),
        "nothing ran"
    );

    env.run(&["session", "start", "alpha/shell"]);
    env.run(&["session", "start", "beta/shell"]);
    let wait_idle = |q: &str| {
        let deadline = Instant::now() + secs(15);
        loop {
            let s = env.show(q);
            if s["status"] == "idle" {
                return s;
            }
            assert!(Instant::now() < deadline, "{q} not idle: {s:#}");
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    let a = wait_idle("alpha/shell");
    let b = wait_idle("beta/shell");
    assert_eq!(
        (a["id"].as_str(), b["id"].as_str()),
        (Some(&*ids[0]), Some(&*ids[1]))
    );
    let (ta, tb) = (
        a["tmux_session"].as_str().unwrap(),
        b["tmux_session"].as_str().unwrap(),
    );
    assert_ne!(ta, tb);
    assert!(ta.starts_with("as-") && tb.starts_with("as-"));
    assert!(env.tmux_has(ta) && env.tmux_has(tb));
    // runtime files and conversations are per session id
    for id in &ids {
        let rt = env.data_dir().join("runtime").join(id);
        assert!(
            rt.join("claude-settings-1.json").is_file(),
            "{}",
            rt.display()
        );
    }
    let (fa, fb) = (env.fake_args(&ids[0]), env.fake_args(&ids[1]));
    assert_eq!(
        (fa[0].as_str(), fb[0].as_str()),
        ("--session-id", "--session-id")
    );
    assert_ne!(fa[1], fb[1], "one conversation each");
    // each is reached by group/title
    env.run(&["session", "send", "alpha/shell", "hello-alpha"]);
    env.run(&["session", "send", "beta/shell", "hello-beta"]);
    let out_a = env.wait_output("alpha/shell", "got: hello-alpha", secs(10));
    let out_b = env.wait_output("beta/shell", "got: hello-beta", secs(10));
    assert!(!out_a.contains("hello-beta") && !out_b.contains("hello-alpha"));
    // renaming one keeps its tmux session
    env.run(&["rename", "beta/shell", "other"]);
    assert_eq!(env.show("beta/other")["tmux_session"], tb);
    assert!(env.tmux_has(tb));
    env.run(&["session", "stop", "shell"]); // unique again
    env.run(&["session", "stop", "beta/other"]);
    assert!(!env.tmux_has(ta) && !env.tmux_has(tb));
}

/// `recover -g` repeats (what the TUI runs on another machine for the
/// groups shown from there): `-g work -g ""` restarts what was running in
/// `work` and in no group; one `-g` is the one group; none is everything.
#[test]
fn recover_takes_several_groups_and_the_ungrouped_ones() {
    let env = Env::new();
    let work = env.work.to_string_lossy().into_owned();
    env.run(&["add", &work, "-t", "w1", "-g", "work"]);
    env.run(&["add", &work, "-t", "o1", "-g", "other"]);
    env.run(&["add", &work, "-t", "loose"]);
    for t in ["w1", "o1", "loose"] {
        env.run(&["session", "start", t]);
    }
    assert!(env.tmux(&["kill-server"]).status.success());
    env.run(&["list"]); // the status pass that records the deaths
    let titles = |v: &Value| -> Vec<String> {
        let mut t: Vec<String> = v["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["title"].as_str().unwrap().to_string())
            .collect();
        t.sort();
        t
    };
    let dry = |groups: &[&str]| -> Vec<String> {
        let mut a = vec!["recover", "--dry-run"];
        for g in groups {
            a.extend(["-g", g]);
        }
        titles(&env.json(&a))
    };
    assert_eq!(dry(&[]), ["loose", "o1", "w1"]);
    assert_eq!(dry(&["work"]), ["w1"]);
    assert_eq!(dry(&["other"]), ["o1"]);
    assert_eq!(dry(&[""]), ["loose"]);
    assert_eq!(dry(&["work", ""]), ["loose", "w1"]);
    assert_eq!(dry(&["work", "work"]), ["w1"]);
    assert_eq!(dry(&[" work ", "other", ""]), ["loose", "o1", "w1"]);
    assert!(dry(&["nobody"]).is_empty());
    // without --yes and without a terminal: refused, nothing started
    let e = env.run_fail(&["recover", "-g", "work", "-g", ""]);
    assert!(e.contains("recover would restart 2 session(s)"), "{e}");

    let done = env.json(&["recover", "--yes", "--spacing", "0", "-g", "work", "-g", ""]);
    assert_eq!(titles(&done), ["loose", "w1"]);
    for i in done["items"].as_array().unwrap() {
        assert_eq!(i["outcome"], "up", "{i:#}");
    }
    for t in ["w1", "loose"] {
        assert!(env.tmux_has(env.show(t)["tmux_session"].as_str().unwrap()));
    }
    // `other` was not touched; it is what is left
    assert_eq!(env.show("o1")["status"], "stopped");
    assert_eq!(dry(&[]), ["o1"]);
}
