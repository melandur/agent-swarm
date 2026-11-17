//! Forks driven through the real binary with the fake `claude` on a
//! private tmux socket: `session fork`, the fork's first launch
//! (`--resume <source> --fork-session`), learning its own conversation id
//! from the SessionStart hook, retries of a fork that never learned it,
//! and the conversation guard around forks.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::process::{Command, Stdio};

use common::{Env, secs, wait_until};
use serde_json::Value;

fn id_of(v: &Value) -> String {
    v["id"].as_str().unwrap().to_string()
}

/// Launch a Claude session `title` (in `group`) and give its conversation
/// content (a first prompt): it can be forked. Returns (id, conversation).
fn source(env: &Env, title: &str, group: Option<&str>) -> (String, String) {
    let work = env.work.to_string_lossy().into_owned();
    let mut args = vec![
        "launch",
        &work,
        "-t",
        title,
        "-c",
        "claude",
        "--message",
        "hello",
    ];
    if let Some(g) = group {
        args.extend(["-g", g]);
    }
    assert_eq!(env.json(&args)["message_sent"], true);
    let id = env
        .json(&["list"])
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["title"] == title && s["group"].as_str() == group)
        .map(id_of)
        .unwrap();
    let mut conv = String::new();
    wait_until("the source's conversation", secs(15), || {
        let s = env.show(&id);
        if s["tool_resumable"] == true && s["status"] == "waiting" {
            conv = s["tool_session_id"].as_str().unwrap().to_string();
            true
        } else {
            false
        }
    });
    (id, conv)
}

/// The fake's argv of the session's latest launch, once it is written
/// for launch generation `launch_gen` (its settings file names it).
fn launch_args(env: &Env, id: &str, launch_gen: i64) -> Vec<String> {
    let path = env.data_dir().join(format!("fake-args-{id}"));
    let settings = format!("claude-settings-{launch_gen}.json");
    let mut args = Vec::new();
    wait_until(&format!("launch {launch_gen} of {id}"), secs(15), || {
        args = std::fs::read_to_string(&path)
            .map(|t| t.lines().map(str::to_string).collect())
            .unwrap_or_default();
        args.iter().any(|a| a.ends_with(&settings))
    });
    args
}

/// Wait until the fork has learned its own conversation id; returns it.
fn own_conversation(env: &Env, id: &str) -> String {
    let mut own = String::new();
    wait_until("the fork's own conversation id", secs(15), || {
        let s = env.show(id);
        if s["fork_from"].is_null() && s["tool_session_id"].is_string() {
            own = s["tool_session_id"].as_str().unwrap().to_string();
            true
        } else {
            false
        }
    });
    own
}

fn wait_detail(env: &Env, id: &str, detail: &str) {
    wait_until(&format!("{id}: {detail}"), secs(15), || {
        env.show(id)["status_detail"] == detail
    });
}

fn switch(env: &Env, name: &str, on: bool) {
    let p = env.data_dir().join(name);
    if on {
        std::fs::write(p, "").unwrap();
    } else {
        std::fs::remove_file(p).unwrap();
    }
}

#[test]
fn a_fork_starts_as_a_fork_then_resumes_its_own_conversation() {
    let env = Env::new();
    let (src, conv) = source(&env, "api", Some("work"));
    let out = env.run(&["session", "fork", "api"]);
    let fork = env.show("work/api-fork");
    let fid = id_of(&fork);
    assert_eq!(
        out,
        format!(
            "forked work/api as work/api-fork ({}) and started it\n",
            &fid[..8]
        )
    );
    assert_eq!(fork["parent_id"], Value::Null, "a peer, not a child");
    assert_eq!(fork["path"], env.show(&src)["path"]);

    // the first launch forks the source's conversation, exactly so
    let args = launch_args(&env, &fid, 1);
    assert_eq!(args.len(), 7, "{args:?}");
    assert_eq!(args[..3], ["--resume", conv.as_str(), "--fork-session"]);
    assert_eq!(args[3], "--settings");
    assert_eq!(args[5], "--append-system-prompt-file");

    // SessionStart (source fork) teaches it its own id
    let own = own_conversation(&env, &fid);
    assert_ne!(own, conv);
    let fork = env.show(&fid);
    assert_eq!(fork["tool_resumable"], true);
    assert_eq!(fork["status_detail"], "fork");
    env.wait_output(&fid, "fake-claude ready (fork)", secs(10));
    // the source keeps its own conversation
    assert_eq!(env.show(&src)["tool_session_id"], conv.as_str());

    // later starts are plain resumes of the fork's own conversation
    env.run(&["session", "restart", &fid]);
    wait_detail(&env, &fid, "resume");
    let args = launch_args(&env, &fid, 2);
    assert_eq!(args[..2], ["--resume", own.as_str()]);
    assert!(!args.contains(&"--fork-session".to_string()), "{args:?}");
    assert_eq!(env.show(&fid)["tool_session_id"], own.as_str());
    env.run(&["session", "stop", &fid]);
    env.run(&["session", "start", &fid]);
    wait_detail(&env, &fid, "resume");
    assert_eq!(launch_args(&env, &fid, 3)[..2], ["--resume", own.as_str()]);
    // ... and the source still resumes its own
    env.run(&["session", "restart", &src]);
    wait_detail(&env, &src, "resume");
    assert_eq!(launch_args(&env, &src, 2)[..2], ["--resume", conv.as_str()]);

    // the fork's completion reaches no inbox (it has no parent)
    env.run(&["session", "send", &fid, "done now"]);
    wait_until("the fork's turn", secs(15), || {
        env.show(&fid)["status_detail"] == "turn-complete"
    });
    assert!(
        env.json(&["inbox", "peek", &src])
            .as_array()
            .unwrap()
            .is_empty()
    );
}

/// A fork whose launch failed, or was stopped, before it learned its own
/// conversation id forks again on its next start: never a plain resume of
/// the source's conversation.
#[test]
fn a_fork_that_never_learned_its_id_forks_again() {
    let env = Env::new();
    let (src, conv) = source(&env, "api", None);
    let fork_form = |args: &[String]| {
        assert_eq!(args[..3], ["--resume", conv.as_str(), "--fork-session"]);
        assert!(
            !args.iter().any(|a| a == "--session-id"),
            "never a fresh start: {args:?}"
        );
    };

    // 1. the first launch dies before any hook
    switch(&env, "fake-fail-before-hooks", true);
    env.run(&["session", "fork", "api"]);
    let fid = id_of(&env.show("api-fork"));
    fork_form(&launch_args(&env, &fid, 1));
    env.wait_status("api-fork", "error", secs(15));
    switch(&env, "fake-fail-before-hooks", false);
    let f = env.show(&fid);
    assert_eq!(f["fork_from"], conv.as_str());
    assert_eq!(f["tool_session_id"], Value::Null);
    let show = env.run(&["session", "show", &fid]);
    assert!(
        show.contains(&format!("fork of        {conv} (its next start forks it)")),
        "{show}"
    );

    // 2. the retry hangs before any hook and is stopped
    switch(&env, "fake-silent", true);
    env.run(&["session", "start", &fid]);
    fork_form(&launch_args(&env, &fid, 2));
    env.run(&["session", "stop", &fid]);
    switch(&env, "fake-silent", false);
    // a late SessionStart of that launch teaches nothing
    let o = env
        .cmd()
        .args([
            "hook",
            "SessionStart",
            "--session",
            &fid,
            "--gen",
            "2",
            "--data-dir",
        ])
        .arg(env.data_dir())
        .stdin(Stdio::piped())
        .spawn()
        .and_then(|mut c| {
            use std::io::Write;
            c.stdin.take().unwrap().write_all(
                br#"{"session_id":"cccccccc-0000-4000-8000-000000000003","source":"fork"}"#,
            )?;
            c.wait()
        })
        .unwrap();
    assert!(o.success());
    let f = env.show(&fid);
    assert_eq!(f["fork_from"], conv.as_str());
    assert_eq!(f["tool_session_id"], Value::Null);

    // 3. the next start forks again, and learns its id this time
    env.run(&["session", "start", &fid]);
    fork_form(&launch_args(&env, &fid, 3));
    let own = own_conversation(&env, &fid);
    assert_ne!(own, conv);
    assert_eq!(env.show(&src)["tool_session_id"], conv.as_str());
}

/// Forking while the source runs is not refused by the conversation guard,
/// nor is restarting the source while the fork's first process runs (its
/// command line names the source's conversation, which it only reads).
/// The fork's own conversation is guarded like any other.
#[test]
fn forks_and_the_conversation_guard() {
    let env = Env::new();
    let (src, conv) = source(&env, "api", None);
    // the source runs (its process holds its conversation)
    assert!(
        agent_swarm::core::procscan::conversation_holders(&conv)
            .iter()
            .any(|h| h.agent_swarm_session.as_deref() == Some(src.as_str()))
    );
    env.run(&["session", "fork", "api", "--title", "side"]);
    let fid = id_of(&env.show("side"));
    let args = launch_args(&env, &fid, 1);
    assert_eq!(args[..3], ["--resume", conv.as_str(), "--fork-session"]);
    let own = own_conversation(&env, &fid);
    // its first process still runs: restarting the source is not refused
    assert!(env.show(&fid)["status"] != "stopped");
    env.run(&["session", "restart", &src]);
    wait_detail(&env, &src, "resume");

    // the fork's own conversation, open in another process: refused
    env.run(&["session", "stop", &fid]);
    let mut holder = Command::new("sh")
        .args(["-c", "sleep 30; exit 0", "claude", "--resume", &own])
        .env_remove("AGENT_SWARM_SESSION_ID")
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    wait_until("the outside holder", secs(10), || {
        !agent_swarm::core::procscan::conversation_holders(&own).is_empty()
    });
    let err = env.run_fail(&["session", "start", &fid]);
    let _ = holder.kill();
    let _ = holder.wait();
    assert!(err.contains("already open in another process"), "{err}");
    assert!(err.contains(&holder.id().to_string()), "{err}");
    assert_eq!(env.show(&fid)["status"], "stopped");
    // with it gone the fork resumes its own conversation
    wait_until("the holder gone", secs(10), || {
        agent_swarm::core::procscan::conversation_holders(&own).is_empty()
    });
    env.run(&["session", "start", &fid]);
    wait_detail(&env, &fid, "resume");
    assert_eq!(launch_args(&env, &fid, 2)[..2], ["--resume", own.as_str()]);
}

#[test]
fn session_fork_cli_text_json_options_and_errors() {
    let env = Env::new();
    let work = env.work.to_string_lossy().into_owned();
    let (src, conv) = source(&env, "api", Some("work"));
    let count = || {
        env.json(&["list", "--no-refresh"])
            .as_array()
            .unwrap()
            .len()
    };

    // --json --no-start: the new session, not started
    let v = env.json(&["session", "fork", "api", "--no-start"]);
    assert_eq!(v["title"], "api-fork");
    assert_eq!(v["group"], "work");
    assert_eq!(v["tool"], "claude");
    assert_eq!(v["fork_from"], conv.as_str());
    assert_eq!(v["tool_session_id"], Value::Null);
    assert_eq!(v["parent_id"], Value::Null);
    assert_eq!(v["status"], "stopped");
    assert_eq!(v["launch_gen"], 0);
    let pending = id_of(&v);
    assert!(!env.data_dir().join(format!("fake-args-{pending}")).exists());

    // --title and --group; the default title is made unique; "" ungroups
    let short = |title: &str, group: &str| -> String {
        let s = env.show(&format!("{group}/{title}"));
        id_of(&s)[..8].to_string()
    };
    let out = env.run(&[
        "session",
        "fork",
        "work/api",
        "--title",
        "spike",
        "--group",
        "lab",
        "--no-start",
    ]);
    assert_eq!(
        out,
        format!("forked work/api as lab/spike ({})\n", short("spike", "lab"))
    );
    let out = env.run(&["session", "fork", "api", "--no-start"]);
    assert_eq!(
        out,
        format!(
            "forked work/api as work/api-fork-2 ({})\n",
            short("api-fork-2", "work")
        )
    );
    let out = env.run(&["session", "fork", "api", "-g", "", "--no-start"]);
    assert_eq!(
        out,
        format!("forked work/api as /api-fork ({})\n", short("api-fork", ""))
    );

    // errors: exit 1, the reason on stderr, nothing on stdout, nothing made
    let before = count();
    let o = env.output(&["--json", "session", "fork", "api", "--title", "api-fork"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(o.stdout.is_empty());
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(
        err.contains("a session titled 'api-fork' already exists in group 'work'"),
        "{err}"
    );
    env.run(&["add", &work, "-t", "sh"]);
    let err = env.run_fail(&["session", "fork", "sh"]);
    assert!(
        err.contains("only Claude sessions can be forked; 'sh' is a shell session"),
        "{err}"
    );
    env.run(&["add", &work, "-t", "quiet", "-c", "claude"]);
    let err = env.run_fail(&["session", "fork", "quiet"]);
    assert!(
        err.contains("'quiet' has no Claude conversation to fork yet"),
        "{err}"
    );
    let err = env.run_fail(&["session", "fork", &pending]);
    assert!(
        err.contains("is a fork without a conversation of its own yet"),
        "{err}"
    );
    let err = env.run_fail(&["session", "fork", "nobody"]);
    assert!(err.contains("no session matches 'nobody'"), "{err}");
    assert_eq!(count(), before + 2, "only the two adds");

    // started (the default): the JSON says so
    let v = env.json(&["session", "fork", "api", "--title", "live"]);
    assert_eq!(v["status"], "starting");
    assert_eq!(v["status_detail"], "forking");
    assert_eq!(v["launch_gen"], 1);
    own_conversation(&env, &id_of(&v));
    // an archived source can be forked
    env.run(&["session", "archive", &src, "--stop"]);
    let v = env.json(&["session", "fork", &src, "--no-start", "--title", "late"]);
    assert_eq!(v["archived_at"], Value::Null);
    assert_eq!(v["fork_from"], conv.as_str());
}
