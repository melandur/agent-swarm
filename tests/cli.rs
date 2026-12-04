//! End-to-end tests driving the real binary against a private tmux socket.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;
#[path = "common/ssh.rs"]
mod ssh_fixture;

use std::io::Write;
use std::process::Stdio;
use std::time::{Duration, Instant};

use common::{Env, secs};
use serde_json::Value;

fn id_of(v: &Value) -> String {
    v["id"].as_str().unwrap().to_string()
}

#[test]
fn shell_lifecycle_add_start_send_output_stop_rm() {
    let env = Env::new();
    let work = env.work.to_string_lossy().into_owned();
    let added = env.json(&["add", &work, "-t", "sh1", "-g", "team"]);
    assert_eq!(added["status"], "stopped");
    assert_eq!(added["tool"], "shell");
    assert_eq!(added["group"], "team");
    let id = id_of(&added);
    let tmux_name = added["tmux_session"].as_str().unwrap().to_string();
    assert!(!env.tmux_has(&tmux_name));

    env.run(&["session", "start", "sh1"]);
    assert!(env.tmux_has(&tmux_name));
    env.wait_status("sh1", "idle", secs(10));

    // starting twice is an error
    let err = env.run_fail(&["session", "start", "sh1"]);
    assert!(err.contains("already running"), "{err}");

    env.run(&["session", "send", "sh1", "echo marker-$((6*7))"]);
    env.wait_output("sh1", "marker-42", secs(10));

    // a long-running foreground command → running
    env.run(&["session", "send", "sh1", "sleep 30"]);
    env.wait_status("sh1", "running", secs(10));
    env.run(&["session", "send", &id[..8], "--no-enter", ""]);

    let status = env.json(&["status"]);
    assert_eq!(status["total"], 1);
    assert_eq!(status["running"], 1);

    let out = env.json(&["session", "output", "sh1", "-n", "5"]);
    assert_eq!(out["id"], id.as_str());
    assert!(out["lines"].as_array().unwrap().len() <= 5);

    env.run(&["session", "stop", "sh1"]);
    assert!(!env.tmux_has(&tmux_name));
    assert_eq!(env.show("sh1")["status"], "stopped");
    assert_eq!(env.show("sh1")["status_source"], "user");

    let groups = env.json(&["group", "list"]);
    assert_eq!(groups[0]["name"], "team");
    assert_eq!(groups[0]["session_count"], 1);

    env.run(&["rename", "sh1", "renamed"]);
    env.run(&["rm", "renamed"]);
    let list = env.json(&["list"]);
    assert!(list.as_array().unwrap().is_empty());
    assert!(!env.data_dir().join("runtime").join(&id).exists());
    let err = env.run_fail(&["rm", "renamed"]);
    assert!(err.contains("no session matches"), "{err}");
}

#[test]
fn rm_running_requires_force() {
    let env = Env::new();
    let work = env.work.to_string_lossy().into_owned();
    let s = env.json(&["add", &work, "-t", "busy"]);
    env.run(&["session", "start", "busy"]);
    let err = env.run_fail(&["rm", "busy"]);
    assert!(err.contains("--force"), "{err}");
    env.run(&["rm", "busy", "--force"]);
    assert!(!env.tmux_has(s["tmux_session"].as_str().unwrap()));
}

#[test]
fn externally_killed_session_is_marked_stopped_once_and_not_respawned() {
    let env = Env::new();
    let work = env.work.to_string_lossy().into_owned();
    let s = env.json(&["add", &work, "-t", "victim"]);
    let id = id_of(&s);
    let name = s["tmux_session"].as_str().unwrap().to_string();
    env.run(&["session", "start", "victim"]);
    env.wait_status("victim", "idle", secs(10));

    assert!(
        env.tmux(&["kill-session", "-t", &format!("={name}")])
            .status
            .success()
    );
    for _ in 0..5 {
        env.run(&["status"]);
        env.run(&["list"]);
    }
    let shown = env.show("victim");
    assert_eq!(shown["status"], "stopped");
    assert_eq!(shown["status_source"], "tmux");
    assert_eq!(shown["status_detail"], "tmux session gone");
    let db = env.db();
    assert_eq!(db.count_events(&id, "status:stopped").unwrap(), 1);
    // nothing brought it back
    assert!(!env.tmux_has(&name));
    std::thread::sleep(Duration::from_millis(300));
    env.run(&["status"]);
    assert!(!env.tmux_has(&name));
    assert_eq!(db.count_events(&id, "status:stopped").unwrap(), 1);

    // explicit restart works
    env.run(&["session", "restart", "victim"]);
    env.wait_status("victim", "idle", secs(10));
}

#[test]
fn whole_server_gone_marks_all_stopped() {
    let env = Env::new();
    let work = env.work.to_string_lossy().into_owned();
    for t in ["a", "b"] {
        env.run(&["add", &work, "-t", t]);
        env.run(&["session", "start", t]);
    }
    env.wait_status("b", "idle", secs(10));
    assert!(env.tmux(&["kill-server"]).status.success());
    let st = env.json(&["status"]);
    assert_eq!(st["stopped"], 2);
}

#[test]
fn send_handles_quotes_specials_and_multiple_lines() {
    let env = Env::new();
    let work = env.work.to_string_lossy().into_owned();
    env.run(&["add", &work, "-t", "q"]);
    env.run(&["session", "start", "q"]);
    env.wait_status("q", "idle", secs(10));
    env.run(&[
        "session",
        "send",
        "q",
        r#"echo 'single $HOME "dq" \back' ; echo semi;colon"#,
    ]);
    let out = env.wait_output("q", "semi", secs(10));
    assert!(out.contains(r#"single $HOME "dq" \back"#), "{out}");
    // multi-line via --message-file on stdin
    let mut child = env
        .cmd()
        .args(["session", "send", "q", "--message-file", "-"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"echo first-$((1+1))\necho second-$((2+2))\n")
        .unwrap();
    assert!(child.wait().unwrap().success());
    let out = env.wait_output("q", "second-4", secs(10));
    assert!(out.contains("first-2"), "{out}");
}

#[test]
fn claude_session_driven_by_hooks_and_resumed_on_restart() {
    let env = Env::new();
    let work = env.work.to_string_lossy().into_owned();
    let launched = env.json(&[
        "launch",
        &work,
        "-t",
        "agent",
        "-c",
        "claude",
        "--message",
        "hello there",
    ]);
    assert_eq!(launched["message_sent"], true);
    let s = &launched["session"];
    let id = id_of(s);

    // SessionStart → idle, UserPromptSubmit → running, Stop → waiting
    let st = env.wait_status("agent", "waiting", secs(15));
    assert_eq!(st["status_source"], "hook");
    assert_eq!(st["status_detail"], "turn-complete");
    let out = env.wait_output("agent", "got: hello there", secs(10));
    assert!(out.contains("fake-claude ready (startup)"), "{out}");
    assert!(!out.contains("HOOK PRINTED"), "hooks must not print: {out}");

    let args = env.fake_args(&id);
    assert_eq!(args[0], "--session-id");
    let conv = args[1].clone();
    assert_eq!(conv.len(), 36);
    assert_eq!(args[2], "--settings");
    let settings: Value =
        serde_json::from_str(&std::fs::read_to_string(&args[3]).unwrap()).unwrap();
    assert!(settings["hooks"]["Stop"].is_array());
    assert_eq!(args[4], "--append-system-prompt-file");
    let identity = std::fs::read_to_string(&args[5]).unwrap();
    assert!(identity.contains(&id));
    assert!(identity.contains("===AGENT_SWARM_DONE==="));
    let env_dump =
        std::fs::read_to_string(env.data_dir().join(format!("fake-args-{id}.env"))).unwrap();
    assert!(
        env_dump.contains(&format!("AGENT_SWARM_SESSION_ID={id}")),
        "{env_dump}"
    );
    assert!(
        env_dump.contains(&format!("AGENT_SWARM_SOCKET={}", env.socket)),
        "{env_dump}"
    );
    assert!(!env_dump.contains("CLAUDE_CONFIG_DIR"), "{env_dump}");

    let shown = env.show("agent");
    assert_eq!(shown["tool_session_id"], conv.as_str());
    assert_eq!(shown["tool_resumable"], true);

    // ack clears an unseen finished turn
    env.run(&["session", "ack", "agent"]);
    assert_eq!(env.show("agent")["status"], "idle");

    // permission prompt notification → waiting (not ack-able)
    env.run(&["session", "send", "agent", "perm please"]);
    let deadline = Instant::now() + secs(10);
    loop {
        let s = env.show("agent");
        if s["status"] == "waiting" && s["status_detail"] == "permission_prompt" {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "never saw permission_prompt: {s:#}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    env.run(&["session", "ack", "agent"]);
    assert_eq!(env.show("agent")["status"], "waiting");

    // restart resumes the same conversation
    env.run(&["session", "restart", "agent"]);
    let deadline = Instant::now() + secs(15);
    loop {
        let s = env.show("agent");
        if s["status"] == "idle" && s["status_detail"] == "resume" {
            break;
        }
        assert!(Instant::now() < deadline, "restart did not resume: {s:#}");
        std::thread::sleep(Duration::from_millis(100));
    }
    let args = env.fake_args(&id);
    assert_eq!(args[0], "--resume");
    assert_eq!(args[1], conv);
    // one settings file per launch generation; the old one is gone
    assert!(args[3].ends_with("claude-settings-2.json"), "{}", args[3]);
    let runtime = env.data_dir().join("runtime").join(&id);
    assert!(!runtime.join("claude-settings-1.json").exists());
    assert_eq!(env.show("agent")["launch_gen"], 2);

    // a hook from the previous launch (gen 1) is ignored
    let o = env
        .cmd()
        .args([
            "hook",
            "SessionEnd",
            "--session",
            &id,
            "--gen",
            "1",
            "--data-dir",
        ])
        .arg(env.data_dir())
        .output()
        .unwrap();
    assert!(o.status.success());
    assert_eq!(env.show("agent")["status"], "idle");

    // a clean exit (SessionEnd hook + process end) → stopped
    env.run(&["session", "send", "agent", "exit"]);
    env.wait_status("agent", "stopped", secs(10));
}

#[test]
fn child_completion_and_exit_reach_parent_inbox() {
    let env = Env::new();
    let work = env.work.to_string_lossy().into_owned();
    env.run(&["launch", &work, "-t", "boss", "-c", "claude"]);
    let out = env.json(&[
        "launch",
        &work,
        "-t",
        "worker",
        "-c",
        "claude",
        "--parent",
        "boss",
        "--message",
        "done with it",
    ]);
    assert_eq!(out["message_sent"], true);
    let children = env.json(&["session", "children", "boss"]);
    assert_eq!(children.as_array().unwrap().len(), 1);
    assert_eq!(children[0]["title"], "worker");

    let deadline = Instant::now() + secs(15);
    let items = loop {
        let items = env.json(&["inbox", "peek", "boss"]);
        if !items.as_array().unwrap().is_empty() {
            break items;
        }
        assert!(Instant::now() < deadline, "no inbox item");
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(items[0]["kind"], "done");
    assert!(
        items[0]["body"]
            .as_str()
            .unwrap()
            .contains("status=ok: fake work complete")
    );

    // the child crashing is reported too
    env.run(&["session", "send", "worker", "crash"]);
    let st = env.wait_status("worker", "error", secs(10));
    assert_eq!(st["status_detail"], "process exited with status 3");
    let drained = env.json(&["inbox", "drain", "boss"]);
    let kinds: Vec<&str> = drained
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, vec!["done", "error"]);
    assert!(
        env.json(&["inbox", "drain", "boss"])
            .as_array()
            .unwrap()
            .is_empty()
    );

    // the failed pane is kept so its output can be read, and start relaunches
    env.wait_output("worker", "crashing", secs(5));
    env.run(&["session", "start", "worker"]);
    env.wait_status("worker", "idle", secs(10));
}

#[test]
fn hook_command_updates_status_and_never_fails() {
    let env = Env::new();
    let work = env.work.to_string_lossy().into_owned();
    let p = env.json(&["add", &work, "-t", "parent"]);
    let s = env.json(&[
        "add", &work, "-t", "h", "-c", "claude", "--parent", "parent",
    ]);
    let id = id_of(&s);

    let o = env.hook(
        "UserPromptSubmit",
        &id,
        r#"{"session_id":"conv-9","hook_event_name":"UserPromptSubmit","prompt":"hi"}"#,
    );
    assert!(o.status.success());
    assert!(
        o.stdout.is_empty(),
        "hook printed: {}",
        String::from_utf8_lossy(&o.stdout)
    );
    let shown = env.show("h");
    assert_eq!(shown["status"], "running");
    assert_eq!(shown["status_source"], "hook");
    assert_eq!(shown["tool_session_id"], "conv-9");

    let o = env.hook(
        "Notification",
        &id,
        r#"{"notification_type":"permission_prompt","message":"Claude needs your permission"}"#,
    );
    assert!(o.status.success() && o.stdout.is_empty());
    assert_eq!(env.show("h")["status"], "waiting");

    // kebab-case event names work too
    let o = env.hook(
        "stop",
        &id,
        r#"{"last_assistant_message":"x\n===AGENT_SWARM_DONE=== status=fail summary=nope"}"#,
    );
    assert!(o.status.success() && o.stdout.is_empty());
    assert_eq!(env.show("h")["status_detail"], "turn-complete");
    let inbox = env.json(&["inbox", "drain", &id_of(&p)]);
    assert_eq!(inbox[0]["kind"], "done");

    // /clear's SessionEnd keeps the session alive
    env.hook("session-end", &id, r#"{"reason":"clear"}"#);
    assert_eq!(env.show("h")["status"], "waiting");

    // garbage, unknown events, unknown sessions, bad args: exit 0, silent
    for (ev, sid, payload) in [
        ("Stop", id.as_str(), "this is not json"),
        ("NoSuchEvent", id.as_str(), "{}"),
        ("Stop", "no-such-session", "{}"),
        ("Stop", id.as_str(), ""),
    ] {
        let o = env.hook(ev, sid, payload);
        assert!(o.status.success(), "{ev} {sid} {payload}");
        assert!(o.stdout.is_empty());
    }
    let o = env.cmd().args(["hook", "--bogus-flag"]).output().unwrap();
    assert!(o.status.success());
    assert!(o.stdout.is_empty());
    // a hook pointing at a missing data dir must not create a database
    let missing = env.root.path().join("nope");
    let o = env
        .cmd()
        .args(["hook", "Stop", "--session", &id, "--data-dir"])
        .arg(&missing)
        .output()
        .unwrap();
    assert!(o.status.success());
    assert!(!missing.exists());
}

#[test]
fn concurrent_hook_processes() {
    let env = Env::new();
    let work = env.work.to_string_lossy().into_owned();
    let s = env.json(&["add", &work, "-t", "busy", "-c", "claude"]);
    let id = id_of(&s);
    let data = env.data_dir();
    let children: Vec<_> = (0..24)
        .map(|i| {
            let ev = if i % 2 == 0 { "PreToolUse" } else { "Stop" };
            let mut c = env
                .cmd()
                .args(["hook", ev, "--session", &id, "--data-dir"])
                .arg(&data)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            c.stdin
                .take()
                .unwrap()
                .write_all(br#"{"session_id":"c"}"#)
                .unwrap();
            c
        })
        .collect();
    for c in children {
        let o = c.wait_with_output().unwrap();
        assert!(o.status.success());
        assert!(o.stdout.is_empty());
    }
    let db = env.db();
    assert_eq!(db.quick_check().unwrap(), "ok");
    let shown = env.show("busy");
    assert!(
        shown["status"] == "running" || shown["status"] == "waiting",
        "{shown:#}"
    );
    let timings = env.json(&["doctor"]);
    let names: Vec<&str> = timings["timings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"hook.total"), "{names:?}");
}

#[test]
fn gc_removes_orphans_but_not_foreign_sessions() {
    let env = Env::new();
    let work = env.work.to_string_lossy().into_owned();
    env.run(&["add", &work, "-t", "real"]);
    env.run(&["session", "start", "real"]);
    let orphan_dir = env
        .data_dir()
        .join("runtime")
        .join("00000000-dead-4000-8000-000000000000");
    std::fs::create_dir_all(&orphan_dir).unwrap();
    std::fs::write(orphan_dir.join("identity.md"), "stale").unwrap();
    assert!(
        env.tmux(&["new-session", "-d", "-s", "as-deadbeef0000", "sleep", "60"])
            .status
            .success()
    );
    assert!(
        env.tmux(&["new-session", "-d", "-s", "keepme", "sleep", "60"])
            .status
            .success()
    );

    let doctor = env.output(&["doctor"]);
    assert!(String::from_utf8_lossy(&doctor.stdout).contains("1 runtime dirs, 1 tmux sessions"));

    let dry = env.json(&["gc", "--dry-run"]);
    assert_eq!(dry["runtime_dirs"].as_array().unwrap().len(), 1);
    assert_eq!(dry["tmux_sessions"][0], "as-deadbeef0000");
    assert!(orphan_dir.exists());

    let r = env.json(&["gc"]);
    assert_eq!(r["tmux_sessions"][0], "as-deadbeef0000");
    assert!(!orphan_dir.exists());
    assert!(!env.tmux_has("as-deadbeef0000"));
    assert!(env.tmux_has("keepme"));
    env.wait_status("real", "idle", secs(10));
}

#[test]
fn session_current_and_env_inside_session() {
    let env = Env::new();
    let work = env.work.to_string_lossy().into_owned();
    let s = env.json(&["add", &work, "-t", "inner"]);
    let id = id_of(&s);
    env.run(&["session", "start", "inner"]);
    env.wait_status("inner", "idle", secs(10));
    env.run(&[
        "session",
        "send",
        "inner",
        "\"$AGENT_SWARM_BIN\" session current; echo rc=$? done-$((6*7))",
    ]);
    // (the typed command line shows too: wait for what only its run prints)
    let out = env.wait_output("inner", "done-42", secs(10));
    assert!(out.contains(&format!("{id} inner")), "{out}");
    assert!(out.contains("rc=0 done-42"), "{out}");
    // outside any session
    let err = env.run_fail(&["session", "current"]);
    assert!(err.contains("not inside"), "{err}");
}

#[test]
fn doctor_version_completion_config_json() {
    let env = Env::new();
    let d = env.json(&["doctor"]);
    assert_eq!(d["ok"], true, "{d:#}");
    let checks = d["checks"].as_array().unwrap();
    let tmux = checks.iter().find(|c| c["name"] == "tmux").unwrap();
    assert_eq!(tmux["level"], "ok");
    let v = env.json(&["version"]);
    assert_eq!(v["version"], env!("CARGO_PKG_VERSION"));
    let comp = env.run(&["completion", "bash"]);
    assert!(comp.contains("agent-swarm"));
    let cfg = env.json(&["config", "show"]);
    assert_eq!(cfg["tmux"]["socket_name"], env.socket.as_str());
    let path = env.json(&["config", "path"]);
    assert_eq!(path["exists"], true);
    // `config init` refuses to overwrite
    let err = env.run_fail(&["config", "init"]);
    assert!(err.contains("already exists"), "{err}");
}

#[test]
fn invalid_config_is_reported_clearly() {
    let env = Env::with_config("bogus_key = 1");
    let err = env.run_fail(&["list"]);
    assert!(err.contains("config error"), "{err}");
    assert!(err.contains("bogus_key"), "{err}");
    let d = env.output(&["--json", "doctor"]);
    assert!(!d.status.success());
    let v: Value = serde_json::from_slice(&d.stdout).unwrap();
    assert_eq!(v["ok"], false);
}

#[test]
fn launch_with_unready_claude_does_not_send() {
    // A claude that never fires hooks (e.g. stuck at the trust dialog):
    // launch must not type the message into it.
    let env = Env::build("", common::Claude::Silent);
    let work = env.work.to_string_lossy().into_owned();
    let o = env.output(&[
        "--json",
        "launch",
        &work,
        "-t",
        "mute",
        "-c",
        "claude",
        "--message",
        "secret-msg",
        "--wait-secs",
        "1",
    ]);
    assert!(!o.status.success());
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["message_sent"], false);
    assert!(
        v["note"].as_str().unwrap().contains("did not report ready"),
        "{v:#}"
    );
    let out = env.wait_output("mute", "waiting forever", secs(5));
    assert!(!out.contains("secret-msg"), "{out}");
    assert_eq!(env.show("mute")["status"], "starting");
}

#[test]
fn custom_tool_status_from_activity() {
    let env = Env::with_config(
        "[tools.ticker]\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"sleep 1; echo tick; sleep 60\"]",
    );
    let work = env.work.to_string_lossy().into_owned();
    let out = env.json(&["launch", &work, "-t", "custom", "-c", "ticker"]);
    assert_eq!(out["session"]["tool"], "ticker");
    env.wait_output("custom", "tick", secs(10));
    // activity window is 3 s: it settles to idle once output stops
    env.wait_status("custom", "idle", secs(15));
}

#[test]
fn launch_message_file_from_stdin() {
    let env = Env::new();
    let work = env.work.to_string_lossy().into_owned();
    let mut child = env
        .cmd()
        .args(["launch", &work, "-t", "fromstdin", "--message-file", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"echo via-stdin-$((5*5))\n")
        .unwrap();
    assert!(child.wait_with_output().unwrap().status.success());
    env.wait_output("fromstdin", "via-stdin-25", secs(10));
}

/// Titles are unique per group (ungrouped sessions count as one group):
/// the same title in several groups, addressed as `group/title` (`/title`
/// when ungrouped); a bare ambiguous title is an error listing them; moves
/// and group deletions that would put two equal titles in one group are
/// refused without changing anything.
#[test]
fn titles_are_unique_per_group_and_addressed_as_group_slash_title() {
    let env = Env::new();
    let work = env.work.to_string_lossy().into_owned();
    let w = id_of(&env.json(&["add", &work, "-t", "shell", "-g", "work"]));
    let p = id_of(&env.json(&["add", &work, "-t", "shell", "-g", "play"]));
    let u = id_of(&env.json(&["add", &work, "-t", "shell"]));
    let err = env.run_fail(&["add", &work, "-t", "shell", "-g", "work"]);
    assert!(
        err.contains("a session titled 'shell' already exists in group 'work'"),
        "{err}"
    );
    let err = env.run_fail(&["add", &work, "-t", "shell"]);
    assert!(
        err.contains("a session titled 'shell' already exists among the ungrouped sessions"),
        "{err}"
    );
    // addressing
    let err = env.run_fail(&["session", "show", "shell"]);
    assert!(err.contains("'shell' is ambiguous; candidates:"), "{err}");
    for (id, name) in [(&w, "work/shell"), (&p, "play/shell"), (&u, "/shell")] {
        assert!(err.contains(&format!("  {}  {name}", &id[..8])), "{err}");
        assert_eq!(id_of(&env.show(name)), *id, "{name}");
    }
    assert_eq!(id_of(&env.show("PLAY/Shell")), p, "case-insensitive");
    assert_eq!(id_of(&env.show(&w[..8])), w, "an id prefix");
    // list --json carries the group for scripts
    let list = env.json(&["list", "--no-refresh"]);
    let mut seen: Vec<(String, String)> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["group"].as_str().unwrap_or("").to_string(),
                s["title"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    seen.sort();
    assert_eq!(
        seen,
        vec![
            (String::new(), "shell".to_string()),
            ("play".into(), "shell".into()),
            ("work".into(), "shell".into())
        ]
    );
    // rename within a group
    env.run(&["add", &work, "-t", "docs", "-g", "play"]);
    let err = env.run_fail(&["rename", "play/docs", "shell"]);
    assert!(err.contains("already exists in group 'play'"), "{err}");
    env.run(&["rename", "play/docs", "notes"]);
    // moves into a group that has the title are refused
    let err = env.run_fail(&["group", "move", "work/shell", "play"]);
    assert!(
        err.contains(
            "cannot move 'shell': a session titled 'shell' already exists in group 'play'"
        ),
        "{err}"
    );
    let err = env.run_fail(&["group", "move", "work/shell"]);
    assert!(err.contains("among the ungrouped sessions"), "{err}");
    assert_eq!(env.show(&w)["group"], "work");
    env.run(&["group", "move", "play/notes", "work"]);
    assert_eq!(env.show("work/notes")["group"], "work");
    // renaming a group: its sessions follow; an existing name is refused
    let err = env.run_fail(&["group", "rename", "work", "play"]);
    assert!(err.contains("a group named 'play' already exists"), "{err}");
    let err = env.run_fail(&["group", "rename", "nope", "x"]);
    assert!(err.contains("nope"), "{err}");
    let out = env.run(&["group", "rename", " work ", " job "]);
    assert!(out.contains("renamed group work to job"), "{out}");
    assert_eq!(env.show(&w)["group"], "job");
    assert_eq!(env.show("job/notes")["group"], "job");
    let v = env.json(&["group", "mv", "job", "work"]);
    assert_eq!(v["group"], "work");
    assert_eq!(v["from"], "job");
    assert_eq!(env.show(&w)["group"], "work");
    // "" is the ungrouped sessions: they all move into a new group
    let err = env.run_fail(&["group", "rename", "", "play"]);
    assert!(err.contains("a group named 'play' already exists"), "{err}");
    // deleting a group whose sessions would clash when ungrouped
    let err = env.run_fail(&["group", "rm", "work"]);
    assert!(
        err.contains("cannot delete group 'work'") && err.contains("'shell'"),
        "{err}"
    );
    assert_eq!(env.json(&["group", "list"]).as_array().unwrap().len(), 2);
    assert_eq!(env.show(&w)["group"], "work");
    env.run(&["rename", "/shell", "old-shell"]);
    env.run(&["group", "rm", "work"]);
    assert_eq!(env.show(&w)["group"], Value::Null);
    assert_eq!(id_of(&env.show("/shell")), w);
    assert_eq!(id_of(&env.show("notes")), id_of(&env.show("/notes")));
    // the ungrouped sessions get a group of their own
    let out = env.run(&["group", "rename", " ", "loose"]);
    assert!(
        out.contains("moved the ungrouped sessions to group loose"),
        "{out}"
    );
    assert_eq!(env.show(&w)["group"], "loose");
    assert_eq!(env.show("loose/notes")["group"], "loose");
    let err = env.run_fail(&["group", "rename", "", "more"]);
    assert!(err.contains("there are no ungrouped sessions"), "{err}");
}

/// Restores a file's permissions, also when an assertion fails meanwhile.
struct ChmodBack(std::path::PathBuf, u32);

impl Drop for ChmodBack {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(self.1));
    }
}

/// The "meant to run" line of `session show`.
fn meant_to_run_line(env: &Env, target: &str) -> String {
    let text = env.run(&["session", "show", target]);
    text.lines()
        .find(|l| l.starts_with("meant to run"))
        .unwrap_or_else(|| panic!("no 'meant to run' line:\n{text}"))
        .to_string()
}

/// `session show` says whether a session runs by its pane, as start,
/// attach and recover decide, never by the status word: an error reported
/// while the process keeps running (a `StopFailure` hook) is running and
/// can be attached; a process that ended is restarted by recover; when
/// tmux cannot be asked the state is unknown, not "not running".
#[test]
fn session_show_decides_running_by_the_pane_not_the_status_word() {
    use std::os::unix::fs::PermissionsExt;
    let env = Env::new();
    let work = env.work.to_string_lossy().into_owned();
    let added = env.json(&["add", &work, "-t", "alpha", "-c", "claude"]);
    let id = id_of(&added);
    let short = id[..8].to_string();
    let name = added["tmux_session"].as_str().unwrap().to_string();
    env.run(&["session", "start", "alpha"]);
    env.wait_status("alpha", "idle", secs(20));
    let o = env.hook("StopFailure", &id, r#"{"error":"overloaded"}"#);
    assert!(o.status.success(), "{o:?}");
    let shown = env.wait_status("alpha", "error", secs(10));
    assert_eq!(shown["status_detail"], "api error: overloaded", "{shown:#}");
    assert_eq!(env.pane_format(&name, "#{pane_dead}"), "0");

    // error status, live pane: running, attachable
    assert_eq!(
        meant_to_run_line(&env, "alpha"),
        format!(
            "meant to run   yes (running although the status is error: its pane is live; \
             attach with `agent-swarm session attach {short}`)"
        )
    );
    let v = env.show("alpha");
    assert_eq!(v["status"], "error", "{v:#}");
    assert_eq!(v["desired_running"], true, "{v:#}");
    assert_eq!(v["pane_live"], true, "{v:#}");
    assert_eq!(v["tmux_error"], Value::Null, "{v:#}");
    // ... which is what the core does: start refuses, recover leaves it
    let err = env.run_fail(&["session", "start", "alpha"]);
    assert!(err.contains("already running"), "{err}");
    let dry = env.json(&["recover", "--dry-run"]);
    assert!(dry["items"].as_array().unwrap().is_empty(), "{dry:#}");

    // tmux cannot be asked (a socket we may not connect to): the state is
    // unknown, never "not running"
    let sock = std::env::var_os("TMUX_TMPDIR")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("/tmp"))
        .join(format!("tmux-{}", {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata("/proc/self").unwrap().uid()
        }))
        .join(&env.socket);
    let mode = std::fs::metadata(&sock).unwrap().permissions().mode();
    let back = ChmodBack(sock.clone(), mode & 0o777);
    std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o000)).unwrap();
    let text = env.output(&["session", "show", "alpha"]);
    let json = env.output(&["--json", "session", "show", "alpha"]);
    drop(back);
    assert!(text.status.success(), "{text:?}");
    let text = String::from_utf8_lossy(&text.stdout).into_owned();
    let line = text
        .lines()
        .find(|l| l.starts_with("meant to run"))
        .unwrap_or_else(|| panic!("{text}"));
    assert!(
        line.starts_with("meant to run   yes (state unknown: tmux could not be asked: "),
        "{line}"
    );
    assert!(line.contains("Permission denied"), "{line}");
    assert!(!text.contains("not running"), "{text}");
    assert!(json.status.success(), "{json:?}");
    let v: Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(v["pane_live"], Value::Null, "{v:#}");
    assert!(
        v["tmux_error"]
            .as_str()
            .is_some_and(|e| e.contains("Permission denied")),
        "{v:#}"
    );
    assert_eq!(v["status"], "error", "{v:#}");
    // reachable again: running
    assert_eq!(env.show("alpha")["pane_live"], true);

    // the process ends: no live pane, still meant to run → recover
    // restarts it (and its dry run says so)
    env.run(&["session", "send", "alpha", "crash"]);
    common::wait_until("the crash recorded", secs(10), || {
        env.run(&["list"]);
        let v = env.show("alpha");
        v["pane_live"] == false && !v["deaths"].as_array().unwrap().is_empty()
    });
    let v = env.show("alpha");
    assert_eq!(v["desired_running"], true, "{v:#}");
    assert_eq!(v["tmux_error"], Value::Null, "{v:#}");
    assert_eq!(
        meant_to_run_line(&env, "alpha"),
        "meant to run   yes (not running: `agent-swarm recover` restarts it)"
    );
    let dry = env.json(&["recover", "--dry-run"]);
    assert_eq!(dry["items"][0]["outcome"], "would_restart", "{dry:#}");

    // stopped by the user: not meant to run (and no tmux server left at
    // all: that is "not running", not "unknown")
    env.run(&["session", "stop", "alpha"]);
    common::wait_until("the tmux server exited", secs(10), || {
        env.server_pid().is_none()
    });
    assert_eq!(
        meant_to_run_line(&env, "alpha"),
        "meant to run   no (not running)"
    );
    let v = env.show("alpha");
    assert_eq!(v["pane_live"], false, "{v:#}");
    assert_eq!(v["tmux_error"], Value::Null, "{v:#}");

    // archived
    env.run(&["session", "archive", "alpha"]);
    assert_eq!(
        meant_to_run_line(&env, "alpha"),
        format!(
            "meant to run   no (not running; archived: `agent-swarm session unarchive {short}` \
             to start it again)"
        )
    );
}

/// Sessions in `work`, `other` and no group that were running when their
/// tmux server went away (so `recover` has them as candidates).
fn three_dead_sessions() -> Env {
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
    env
}

/// `recover` at a terminal with several `-g` (and `""`, the sessions
/// without a group) shows the plan of just those groups and asks; "n"
/// restarts nothing, "y" restarts exactly those; a group with nothing to
/// recover does not ask.
#[test]
fn recover_at_a_terminal_asks_for_the_chosen_groups_only() {
    let env = three_dead_sessions();
    let bin = ssh_fixture::q(common::BIN);
    let shell = format!(
        "{bin} recover -g nobody; echo \"RC0=$?\"\n\
         {bin} recover -g ' work ' -g '' --spacing 0; echo \"RC1=$?\"\n\
         {bin} recover -g work -g '' --spacing 0; echo \"RC2=$?\"\n"
    );
    let t = ssh_fixture::Terminal::run(&env, "xterm-256color", &shell);
    let s = t.wait_for("Restart 2 session(s), one every ", secs(20));
    assert!(s.contains("nothing to recover\nRC0=0"), "{s}");
    let plan: String = s
        .split("These sessions were meant to be running:")
        .nth(1)
        .unwrap()
        .to_string();
    assert!(plan.contains("w1") && plan.contains("loose"), "{s}");
    assert!(!plan.contains("o1"), "{s}");
    t.keys(&["n", "Enter"], false);
    let s = t.wait_for("RC1=", secs(20));
    assert!(s.contains("nothing restarted\nRC1=0"), "{s}");
    assert_eq!(env.show("w1")["status"], "stopped");
    // the second prompt
    let deadline = Instant::now() + secs(20);
    while t.screen().matches("Restart 2 session(s)").count() < 2 {
        assert!(Instant::now() < deadline, "{}", t.screen());
        std::thread::sleep(Duration::from_millis(50));
    }
    t.keys(&["y", "Enter"], false);
    let s = t.wait_for("RC2=", secs(30));
    assert!(s.contains("RC2=0"), "{s}");
    for title in ["w1", "loose"] {
        let v = env.show(title);
        assert!(
            env.tmux_has(v["tmux_session"].as_str().unwrap()),
            "{title}: {s}"
        );
    }
    assert_eq!(env.show("o1")["status"], "stopped");
}
