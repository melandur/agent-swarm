//! agent-deck parity features: archive, urgent child events, waking idle
//! parents, `send` between sessions, a read-only `doctor` and atomic titles.
//! Private tmux sockets only; Claude is always the fake from tests/common.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::process::Stdio;
use std::time::{Duration, Instant};

use agent_swarm::core::{Status, StatusSource};
use common::{Env, secs};
use serde_json::Value;

fn id_of(v: &Value) -> String {
    v["id"].as_str().unwrap().to_string()
}

fn titles(v: &Value) -> Vec<String> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|s| s["title"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn archive_hides_sessions_and_blocks_start() {
    let env = Env::new();
    let work = env.work.to_string_lossy().into_owned();
    env.run(&["add", &work, "-t", "keep"]);
    env.run(&["add", &work, "-t", "old"]);
    env.run(&["session", "start", "old"]);
    env.wait_status("old", "idle", secs(10));

    let err = env.run_fail(&["session", "archive", "old"]);
    assert!(err.contains("--stop"), "{err}");
    let a = env.json(&["session", "archive", "old", "--stop"]);
    assert!(a["archived_at"].is_i64(), "{a:#}");
    assert_eq!(a["status"], "stopped");

    assert_eq!(titles(&env.json(&["list"])), vec!["keep"]);
    assert_eq!(titles(&env.json(&["list", "--archived"])), vec!["old"]);
    assert_eq!(titles(&env.json(&["list", "--all"])).len(), 2);
    assert_eq!(env.json(&["status"])["total"], 1);
    let err = env.run_fail(&["session", "start", "old"]);
    assert!(err.contains("archived"), "{err}");
    let shown = env.run(&["session", "show", "old"]);
    assert!(shown.contains("archived"), "{shown}");

    // the status pass leaves archived rows alone
    let id = id_of(&env.show("old"));
    env.db()
        .set_status(&id, Status::Running, StatusSource::User, None, 1)
        .unwrap();
    env.run(&["list"]);
    env.run(&["status"]);
    assert_eq!(env.show("old")["status"], "running");

    env.run(&["session", "unarchive", "old"]);
    assert_eq!(titles(&env.json(&["list"])).len(), 2);
    // ... and reconciles it again once unarchived
    assert_eq!(env.show("old")["status"], "stopped");
    env.run(&["session", "start", "old"]);
    env.wait_status("old", "idle", secs(10));
}

#[test]
fn need_lines_and_questions_post_urgent_items() {
    let env = Env::new();
    let work = env.work.to_string_lossy().into_owned();
    let p = env.json(&["add", &work, "-t", "boss", "-c", "claude"]);
    let c = env.json(&[
        "add", &work, "-t", "kid", "-c", "claude", "--parent", "boss",
    ]);
    let pid = id_of(&p);
    let cid = id_of(&c);
    env.hook(
        "Stop",
        &cid,
        r#"{"last_assistant_message":"Looked around.\nNEED: credentials for the staging db\nwaiting"}"#,
    );
    env.hook(
        "Stop",
        &cid,
        r#"{"last_assistant_message":"Two ways to do it.\nShould I refactor first?"}"#,
    );
    env.hook("Stop", &cid, r#"{"last_assistant_message":"All good."}"#);
    let items = env.json(&["inbox", "drain", &pid]);
    let items = items.as_array().unwrap();
    assert_eq!(items.len(), 2, "{items:#?}");
    assert!(items.iter().all(|i| i["kind"] == "urgent"));
    assert!(
        items[0]["body"]
            .as_str()
            .unwrap()
            .contains("NEED: credentials for the staging db")
    );
    assert!(
        items[1]["body"]
            .as_str()
            .unwrap()
            .contains("question: Should I refactor first?")
    );
    assert_eq!(items[0]["from_session_id"], cid.as_str());
}

/// Count lines of `target`'s pane output containing `needle`.
fn count_in_output(env: &Env, target: &str, needle: &str) -> usize {
    let o = env.output(&["session", "output", target, "-n", "500"]);
    String::from_utf8_lossy(&o.stdout).matches(needle).count()
}

fn wait_for_count(env: &Env, target: &str, needle: &str, n: usize, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        // each `list` is a status pass, which is where wakes happen
        env.run(&["list"]);
        if count_in_output(env, target, needle) >= n {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{target} never showed {needle:?} x{n}; output:\n{}",
            String::from_utf8_lossy(
                &env.output(&["session", "output", target, "-n", "80"])
                    .stdout
            )
        );
        std::thread::sleep(Duration::from_millis(150));
    }
}

#[test]
fn wake_parents_types_each_child_event_into_the_idle_parent_once() {
    let env = Env::with_config("[inbox]\nwake_parents = true\n");
    let work = env.work.to_string_lossy().into_owned();
    env.run(&["launch", &work, "-t", "boss", "-c", "claude"]);
    env.wait_status("boss", "idle", secs(15));
    let kid = env.json(&[
        "launch",
        &work,
        "-t",
        "kid",
        "-c",
        "claude",
        "--parent",
        "boss",
        "--message",
        "done now",
    ]);
    assert_eq!(kid["message_sent"], true);
    let kid_id = id_of(&kid["session"]);

    let done =
        format!("got: [agent-swarm from:{kid_id}] done status=ok summary=fake work complete");
    wait_for_count(&env, "boss", &done, 1, secs(20));
    // the parent ran a turn because of it (fake claude: prompt → Stop)
    env.wait_status("boss", "waiting", secs(10));
    for _ in 0..6 {
        env.run(&["list"]);
        env.run(&["status"]);
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(
        count_in_output(&env, "boss", &done),
        1,
        "woken more than once"
    );
    // waking does not consume the inbox
    let items = env.json(&["inbox", "peek", "boss"]);
    assert_eq!(items[0]["kind"], "done");

    // a shell child that fails: the error reaches the (turn-complete) parent
    let sh = env.json(&["add", &work, "-t", "shkid", "--parent", "boss"]);
    let sh_id = id_of(&sh);
    env.run(&["session", "start", "shkid"]);
    env.wait_status("shkid", "idle", secs(10));
    env.run(&["session", "send", "shkid", "exit 3"]);
    let err = format!("got: [agent-swarm from:{sh_id}] error process exited with status 3");
    wait_for_count(&env, "boss", &err, 1, secs(20));
    for _ in 0..6 {
        env.run(&["list"]);
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(count_in_output(&env, "boss", &err), 1);
    assert_eq!(count_in_output(&env, "boss", &done), 1);
    let db = env.db();
    assert_eq!(
        db.count_events(&id_of(&env.show("boss")), "wake").unwrap(),
        2
    );
}

#[test]
fn without_wake_parents_parents_are_never_typed_into() {
    let env = Env::new();
    let work = env.work.to_string_lossy().into_owned();
    env.run(&["launch", &work, "-t", "boss", "-c", "claude"]);
    env.wait_status("boss", "idle", secs(15));
    env.run(&[
        "launch",
        &work,
        "-t",
        "kid",
        "-c",
        "claude",
        "--parent",
        "boss",
        "--message",
        "done now",
    ]);
    let deadline = Instant::now() + secs(15);
    while env
        .json(&["inbox", "peek", "boss"])
        .as_array()
        .unwrap()
        .is_empty()
    {
        assert!(Instant::now() < deadline, "no inbox item");
        std::thread::sleep(Duration::from_millis(100));
    }
    for _ in 0..5 {
        env.run(&["list"]);
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(count_in_output(&env, "boss", "[agent-swarm from:"), 0);
    assert_eq!(env.show("boss")["status"], "idle");
}

#[test]
fn send_between_sessions_is_prefixed_with_the_sender() {
    let env = Env::new();
    let work = env.work.to_string_lossy().into_owned();
    let boss = env.json(&["add", &work, "-t", "boss", "-c", "claude"]);
    let boss_id = id_of(&boss);
    env.run(&["launch", &work, "-t", "kid", "-c", "claude"]);
    env.run(&["launch", &work, "-t", "sh"]);
    env.wait_status("kid", "idle", secs(15));
    env.wait_status("sh", "idle", secs(10));

    let send = |args: &[&str]| {
        let o = env
            .cmd()
            .env("AGENT_SWARM_SESSION_ID", &boss_id)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).into_owned()
    };
    let out = send(&["--json", "session", "send", "kid", "hello kid"]);
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["from"], boss_id.as_str());
    env.wait_output(
        "kid",
        &format!("got: [agent-swarm from:{boss_id}] hello kid"),
        secs(10),
    );
    send(&["session", "send", "kid", "--raw", "plain text"]);
    env.wait_output("kid", "got: plain text", secs(10));
    // shells get the text unchanged (the prefix would become part of the command)
    send(&["session", "send", "sh", "echo shell-$((20+2))"]);
    env.wait_output("sh", "shell-22", secs(10));
    assert_eq!(count_in_output(&env, "sh", "[agent-swarm from:"), 0);
    // outside any session: no prefix
    env.run(&["session", "send", "kid", "from the user"]);
    env.wait_output("kid", "got: from the user", secs(10));
}

#[test]
fn doctor_is_read_only() {
    // a fresh setup: doctor must not even create the database
    let env = Env::new();
    let d = env.json(&["doctor"]);
    assert_eq!(d["ok"], true, "{d:#}");
    assert!(!env.data_dir().join("agent-swarm.db").exists());
    assert!(!env.data_dir().join("runtime").exists());

    let work = env.work.to_string_lossy().into_owned();
    let s = env.json(&["add", &work, "-t", "ghost"]);
    let id = id_of(&s);
    // the DB says running, but there is no tmux session: a real pass would
    // mark it stopped and log an event
    let db = env.db();
    db.set_status(&id, Status::Running, StatusSource::User, Some("x"), 1)
        .unwrap();
    let before = db.get_session(&id).unwrap().unwrap();
    let events_before = db.event_count().unwrap();
    let metrics_before = db.list_metrics().unwrap();

    let d = env.json(&["doctor"]);
    let pass = d["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "status pass")
        .unwrap();
    let msg = pass["message"].as_str().unwrap();
    assert!(
        msg.contains("dry run") && msg.contains("1 pending changes"),
        "{msg}"
    );
    let text = env.run(&["doctor"]);
    assert!(text.contains("pending changes"), "{text}");

    assert_eq!(db.get_session(&id).unwrap().unwrap(), before);
    assert_eq!(db.event_count().unwrap(), events_before);
    assert_eq!(db.list_metrics().unwrap(), metrics_before);
    // a normal command still applies the change
    env.run(&["list"]);
    assert_eq!(env.show("ghost")["status"], "stopped");
}

#[test]
fn concurrent_adds_never_duplicate_a_title() {
    let env = Env::new();
    let work = env.work.to_string_lossy().into_owned();
    env.run(&["status"]); // create the store first
    let spawn_all = |title: Option<&str>| -> Vec<std::process::Output> {
        let children: Vec<_> = (0..8)
            .map(|_| {
                let mut c = env.cmd();
                c.args(["add", &work]);
                if let Some(t) = title {
                    c.args(["-t", t]);
                }
                c.stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap()
            })
            .collect();
        children
            .into_iter()
            .map(|c| c.wait_with_output().unwrap())
            .collect()
    };
    let explicit = spawn_all(Some("dup"));
    let ok = explicit.iter().filter(|o| o.status.success()).count();
    assert_eq!(ok, 1, "exactly one add may win");
    for o in explicit.iter().filter(|o| !o.status.success()) {
        let e = String::from_utf8_lossy(&o.stderr);
        assert!(e.contains("already exists"), "{e}");
    }
    let defaulted = spawn_all(None);
    assert!(defaulted.iter().all(|o| o.status.success()));
    let mut t = titles(&env.json(&["list", "--no-refresh"]));
    assert_eq!(t.len(), 9);
    t.sort();
    t.dedup();
    assert_eq!(t.len(), 9, "{t:?}");
}
