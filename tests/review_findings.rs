//! Regression tests for the independent review's findings (numbers refer to
//! its list) and for bugs found while extending the suite. Every test uses
//! the private tmux socket and private dirs of `common::Env`; Claude is always
//! the fake from tests/common.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use common::{Env, secs, wait_until};
use serde_json::Value;

fn id_of(v: &Value) -> String {
    v["id"].as_str().unwrap().to_string()
}

fn deaths(env: &Env, title: &str) -> Vec<Value> {
    env.show(title)["deaths"].as_array().unwrap().clone()
}

fn tmux_name(env: &Env, title: &str) -> String {
    env.show(title)["tmux_session"]
        .as_str()
        .unwrap()
        .to_string()
}

fn uid() -> u32 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/proc/self").map(|m| m.uid()).unwrap()
}

/// Kills a tmux server that a buggy run might have started under another
/// `TMUX_TMPDIR`, and restores socket permissions changed by a test.
struct SocketGuard {
    tmpdir: Option<PathBuf>,
    socket: String,
    chmod_back: Option<PathBuf>,
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        if let Some(p) = &self.chmod_back {
            let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700));
        }
        if let Some(t) = &self.tmpdir {
            let _ = Command::new("tmux")
                .env("TMUX_TMPDIR", t)
                .args(["-L", &self.socket, "kill-server"])
                .stdin(Stdio::null())
                .output();
        }
    }
}

fn start_shells(env: &Env, titles: &[&str]) {
    let work = env.work.to_string_lossy().into_owned();
    for t in titles {
        env.run(&["add", &work, "-t", t]);
        env.run(&["session", "start", t]);
    }
    for t in titles {
        env.wait_status(t, "idle", secs(20));
    }
}

// ----- finding 1: an unreachable server is not "every session died" --------

#[test]
fn f1_a_server_hidden_by_another_tmux_tmpdir_is_not_declared_dead() {
    let env = Env::new();
    start_shells(&env, &["a", "b"]);
    let alt = env.root.path().join("other-tmux-tmpdir");
    std::fs::create_dir_all(&alt).unwrap();
    let _guard = SocketGuard {
        tmpdir: Some(alt.clone()),
        socket: env.socket.clone(),
        chmod_back: None,
    };
    let hidden = |args: &[&str]| {
        env.cmd()
            .env("TMUX_TMPDIR", &alt)
            .args(args)
            .output()
            .unwrap()
    };
    // a pass that cannot see the server must not record deaths
    let o = hidden(&["--json", "list"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("warning"), "{err}");
    for t in ["a", "b"] {
        assert!(deaths(&env, t).is_empty(), "{t}: {:#}", env.show(t));
        assert_eq!(env.show(t)["status"], "idle");
    }
    // recover and start refuse instead of starting a second server
    let o = hidden(&["recover", "--yes", "--spacing", "0"]);
    assert!(!o.status.success(), "recover ran with an unreliable view");
    let o = hidden(&["session", "start", "a"]);
    assert!(!o.status.success());
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("alive"), "{err}");
    assert!(
        !alt.join(format!("tmux-{}", uid()))
            .join(&env.socket)
            .exists(),
        "a second tmux server was started"
    );
    // the real view is intact
    for t in ["a", "b"] {
        assert!(env.tmux_has(&tmux_name(&env, t)));
    }
    let list = env.json(&["list"]);
    assert!(
        list.as_array()
            .unwrap()
            .iter()
            .all(|s| s["status"] == "idle")
    );
    assert!(deaths(&env, "a").is_empty());
}

#[test]
fn f1_a_socket_we_may_not_connect_to_is_a_tmux_error_not_a_dead_server() {
    use std::os::unix::fs::PermissionsExt;
    let env = Env::new();
    start_shells(&env, &["a"]);
    let sock = std::env::var_os("TMUX_TMPDIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join(format!("tmux-{}", uid()))
        .join(&env.socket);
    let mode = std::fs::metadata(&sock).unwrap().permissions().mode();
    let _guard = SocketGuard {
        tmpdir: None,
        socket: env.socket.clone(),
        chmod_back: Some(sock.clone()),
    };
    std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o000)).unwrap();
    let o = env.output(&["--json", "list"]);
    std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(mode & 0o777)).unwrap();
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("Permission denied"), "{err}");
    assert!(deaths(&env, "a").is_empty(), "{:#}", env.show("a"));
    assert_eq!(env.show("a")["status"], "idle");
}

/// tmux's stderr on a failed call, judged against our socket, which exists
/// (a live private server): only "no server running" and a missing socket
/// file mean "no server".
#[test]
fn f1_tmux_stderr_is_classified_strictly() {
    use agent_swarm::core::tmux::{Tmux, TmuxError};
    let env = Env::new();
    start_shells(&env, &["a"]);
    let dir = tempfile::tempdir().unwrap();
    for (stderr, no_server) in [
        ("no server running on /tmp/tmux-1/x", Some(true)),
        (
            "error connecting to /tmp/tmux-1/x (No such file or directory)",
            Some(true),
        ),
        (
            "error connecting to /tmp/tmux-1/x (Permission denied)",
            None,
        ),
        (
            "error connecting to /tmp/tmux-1/x (Resource temporarily unavailable)",
            None,
        ),
        ("server exited unexpectedly", None),
    ] {
        let fake = dir.path().join(format!("tmux-{}", stderr.len()));
        std::fs::write(&fake, format!("#!/bin/sh\necho '{stderr}' >&2\nexit 1\n")).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let t = Tmux::new(
            &fake.to_string_lossy(),
            &env.socket,
            Duration::from_secs(10),
        );
        let mut r = t.list_panes();
        for _ in 0..100 {
            match &r {
                Err(TmuxError::Spawn(e)) if e.raw_os_error() == Some(26) => {
                    std::thread::sleep(Duration::from_millis(20));
                    r = t.list_panes();
                }
                _ => break,
            }
        }
        match no_server {
            Some(_) => assert!(!r.unwrap().server_running, "{stderr}"),
            None => assert!(r.is_err(), "{stderr}: {r:?}"),
        }
    }
}

#[test]
fn f1_own_previous_process_still_holding_the_conversation_blocks_the_start() {
    let env = Env::new();
    let work = env.work.to_string_lossy().into_owned();
    let s = env.json(&["add", &work, "-t", "agent", "-c", "claude"]);
    let id = id_of(&s);
    let conv = "0a1b2c3d-5555-4222-8333-444455556666";
    env.db().set_tool_session(&id, Some(conv), true).unwrap();
    // a leftover process of this very session still has it open
    let mut holder = Command::new("sh")
        .args(["-c", "sleep 30; exit 0", "claude", "--resume", conv])
        .env("AGENT_SWARM_SESSION_ID", &id)
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let t = Instant::now();
    let o = env.output(&["session", "start", "agent"]);
    let _ = holder.kill();
    let _ = holder.wait();
    assert!(!o.status.success(), "started while its old process lives");
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains(&holder.id().to_string()), "{err}");
    assert!(t.elapsed() < secs(20));
    assert!(!env.tmux_has(&tmux_name(&env, "agent")));
}

// ----- finding 2: typing goes to the launch's pane, wakes need a real prompt -

#[test]
fn f2_send_and_wakes_target_the_launch_pane_not_an_active_split() {
    let env = Env::with_config("[inbox]\nwake_parents = true\n");
    let work = env.work.to_string_lossy().into_owned();
    env.run(&["launch", &work, "-t", "boss", "-c", "claude"]);
    env.wait_status("boss", "idle", secs(20));
    let name = tmux_name(&env, "boss");
    let launch_pane = env.pane_ids(&name)[0].clone();
    // the user splits the window: the new (shell-like) pane is active
    let split_out = env.root.path().join("split.out");
    let o = env.tmux(&[
        "split-window",
        "-t",
        &format!("={name}:"),
        "--",
        "/bin/sh",
        "-c",
        &format!("cat > '{}'", split_out.display()),
    ]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(env.pane_ids(&name).len(), 2);
    env.run(&["session", "send", "boss", "hello-launch-pane"]);
    wait_until("the launch pane to get the text", secs(20), || {
        env.capture_pane_id(&launch_pane)
            .contains("got: hello-launch-pane")
    });
    // a child's report is typed into the launch pane too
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
    wait_until("the wake in the launch pane", secs(30), || {
        env.run(&["list"]);
        env.capture_pane_id(&launch_pane)
            .contains("[agent-swarm from:")
    });
    let split = std::fs::read_to_string(&split_out).unwrap_or_default();
    assert!(!split.contains("hello-launch-pane"), "{split}");
    assert!(!split.contains("agent-swarm"), "{split}");
}

#[test]
fn f2_a_session_without_a_known_launch_pane_and_several_panes_refuses_typing() {
    let env = Env::new();
    start_shells(&env, &["sh"]);
    let name = tmux_name(&env, "sh");
    let id = id_of(&env.show("sh"));
    env.db()
        .conn()
        .execute(
            "UPDATE sessions SET launch_pane_id = NULL WHERE id = ?1",
            [&id],
        )
        .unwrap();
    // one pane: unambiguous, typing works
    env.run(&["session", "send", "sh", "echo single-$((1+1))"]);
    env.wait_output("sh", "single-2", secs(10));
    let o = env.tmux(&[
        "split-window",
        "-t",
        &format!("={name}:"),
        "--",
        "sleep",
        "60",
    ]);
    assert!(o.status.success());
    let err = env.run_fail(&["session", "send", "sh", "echo nope"]);
    assert!(err.contains("pane"), "{err}");
}

// ----- finding 3: tmux processes never hold a conversation ------------------

#[test]
fn f3_the_claude_session_that_started_the_server_can_be_restarted() {
    let env = Env::new();
    let work = env.work.to_string_lossy().into_owned();
    // claude first: the tmux server's argv carries its --session-id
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
    env.wait_status("agent", "waiting", secs(20));
    env.run(&["launch", &work, "-t", "sh"]);
    env.wait_status("sh", "idle", secs(20));
    let id = id_of(&env.show("agent"));
    env.run(&["session", "stop", "agent"]);
    env.run(&["session", "start", "agent"]);
    env.wait_status("agent", "idle", secs(20));
    assert_eq!(env.fake_args(&id)[0], "--resume");
    env.run(&["session", "restart", "agent"]);
    env.wait_status("agent", "idle", secs(20));
    assert_eq!(env.show("agent")["launch_gen"], 3);
    assert_eq!(env.fake_args(&id)[0], "--resume");
}

#[test]
fn f3_procscan_ignores_tmux_and_childless_shell_wrappers() {
    use agent_swarm::core::procscan::conversation_holders;
    let dir = tempfile::tempdir().unwrap();
    let tmux_like = dir.path().join("tmux");
    std::os::unix::fs::symlink("/bin/sh", &tmux_like).unwrap();
    let u1 = "0a1b2c3d-6666-4222-8333-444455556661";
    let u2 = "0a1b2c3d-6666-4222-8333-444455556662";
    let u3 = "0a1b2c3d-6666-4222-8333-444455556663";
    // a process named tmux whose argv carries the conversation
    let mut a = Command::new(&tmux_like)
        .args(["-c", "sleep 30; exit 0", "tmux", "--resume", u1])
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    // a shell whose command string mentions it but has no child (claude
    // ended, the wrapper lingers in a builtin)
    let mut b = Command::new("sh")
        .args(["-c", &format!("read x # claude --resume {u2}")])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    // a shell wrapper that still runs a child: counts
    let mut c = Command::new("sh")
        .args(["-c", &format!("sleep 30; true # claude --resume {u3}")])
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let mut found_c = false;
    let deadline = Instant::now() + secs(10);
    while Instant::now() < deadline {
        found_c = conversation_holders(u3).iter().any(|h| h.pid == c.id());
        if found_c {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let ha = conversation_holders(u1);
    let hb = conversation_holders(u2);
    for p in [&mut a, &mut b, &mut c] {
        let _ = p.kill();
        let _ = p.wait();
    }
    assert!(found_c, "a wrapper with a live child is a holder");
    assert!(ha.is_empty(), "{ha:?}");
    assert!(hb.is_empty(), "{hb:?}");
}

// ----- finding 4: a recently written transcript is not resumed ---------------

fn transcript(env: &Env, conv: &str, age: Duration) -> PathBuf {
    let dir = env.root.path().join("home/.claude/projects/-some-project");
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join(format!("{conv}.jsonl"));
    std::fs::write(&p, "{}\n").unwrap();
    let f = std::fs::File::options().write(true).open(&p).unwrap();
    f.set_modified(std::time::SystemTime::now() - age).unwrap();
    p
}

#[test]
fn f4_a_conversation_written_elsewhere_just_now_is_not_resumed() {
    let env = Env::new();
    let work = env.work.to_string_lossy().into_owned();
    let s = env.json(&["add", &work, "-t", "imported", "-c", "claude"]);
    let id = id_of(&s);
    let conv = "0a1b2c3d-7777-4222-8333-444455556666";
    env.db().set_tool_session(&id, Some(conv), true).unwrap();
    // agent-deck (or anything) wrote to it a moment ago, after /clear its
    // argv no longer names it
    let p = transcript(&env, conv, Duration::from_secs(2));
    let err = env.run_fail(&["session", "start", "imported"]);
    assert!(err.contains("modified"), "{err}");
    assert!(!env.tmux_has(&tmux_name(&env, "imported")));
    // quiet for a while: resumed
    let f = std::fs::File::options().write(true).open(&p).unwrap();
    f.set_modified(std::time::SystemTime::now() - Duration::from_secs(3600))
        .unwrap();
    env.run(&["session", "start", "imported"]);
    wait_until("the resume", secs(20), || {
        env.data_dir().join(format!("fake-args-{id}")).exists()
    });
    assert_eq!(env.fake_args(&id)[..2], ["--resume", conv]);
}

// ----- finding 5: restart and stop are not deaths ----------------------------

#[test]
fn f5_restart_of_a_live_session_records_no_death_and_tells_no_parent() {
    let env = Env::new();
    let work = env.work.to_string_lossy().into_owned();
    let p = env.json(&["add", &work, "-t", "boss"]);
    env.run(&["add", &work, "-t", "kid", "--parent", "boss"]);
    env.run(&["session", "start", "kid"]);
    env.wait_status("kid", "idle", secs(20));
    for _ in 0..2 {
        env.run(&["session", "restart", "kid"]);
        env.wait_status("kid", "idle", secs(20));
    }
    assert!(deaths(&env, "kid").is_empty(), "{:#}", env.show("kid"));
    assert!(
        env.json(&["inbox", "peek", &id_of(&p)])
            .as_array()
            .unwrap()
            .is_empty()
    );
    let s = env.show("kid");
    assert_eq!(s["launch_gen"], 3);
    assert_eq!(s["desired_running"], true);
}

#[test]
fn f5_stop_racing_status_passes_records_no_death() {
    let env = Env::new();
    let work = env.work.to_string_lossy().into_owned();
    let s = env.json(&["add", &work, "-t", "racer"]);
    let id = id_of(&s);
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let passer = {
        let ctx = env.ctx();
        let stop = stop.clone();
        std::thread::spawn(move || {
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let _ = ctx.status_engine().pass();
            }
        })
    };
    let ctx = env.ctx();
    for _ in 0..8 {
        ctx.start_session(&id).unwrap();
        wait_until("the shell to come up", secs(20), || {
            ctx.is_running(&ctx.get_session(&id).unwrap()).unwrap()
        });
        let s = ctx.stop_session(&id).unwrap();
        assert!(!s.desired_running);
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    passer.join().unwrap();
    assert!(ctx.deaths(&id, 50).unwrap().is_empty());
}

// ----- finding 6: concurrent starts make exactly one launch ------------------

#[test]
fn f6_two_concurrent_starts_make_one_launch_and_no_death() {
    let env = Env::new();
    let work = env.work.to_string_lossy().into_owned();
    let s = env.json(&["add", &work, "-t", "twice"]);
    let id = id_of(&s);
    for round in 0..4 {
        let barrier = Arc::new(Barrier::new(2));
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let ctx = env.ctx();
                let id = id.clone();
                let b = barrier.clone();
                std::thread::spawn(move || {
                    b.wait();
                    ctx.start_session(&id).map(|s| s.launch_gen)
                })
            })
            .collect();
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let ok = results.iter().filter(|r| r.is_ok()).count();
        assert_eq!(ok, 1, "round {round}: {results:?}");
        let ctx = env.ctx();
        assert!(ctx.deaths(&id, 50).unwrap().is_empty(), "round {round}");
        let row = ctx.get_session(&id).unwrap();
        assert_eq!(row.launch_gen, round + 1);
        assert_ne!(row.status.as_str(), "error");
        ctx.stop_session(&id).unwrap();
    }
}

// ----- findings 7 and 8: tmux must not reinterpret our arguments --------------

#[test]
fn f7_paths_with_format_characters_start_in_the_right_directory() {
    let env = Env::with_config(
        "[tools.pwd]\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"pwd -P > pwd.out; exec sleep 60\"]\n",
    );
    for (i, name) in [
        "C#Sharp",
        "a##b",
        "x#{session_name}y",
        "p#(echo hi)q",
        "h#[fg=red]",
        "t##[z",
        "q#,x",
        "r#}y",
        "end#",
        "#S#H#P",
    ]
    .iter()
    .enumerate()
    {
        let dir = env.work.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let title = format!("p{i}");
        env.run(&["add", &dir.to_string_lossy(), "-t", &title, "-c", "pwd"]);
        env.run(&["session", "start", &title]);
        let out = dir.join("pwd.out");
        wait_until(&format!("pwd of {name}"), secs(20), || out.exists());
        wait_until("pwd written", secs(5), || {
            !std::fs::read_to_string(&out).unwrap().is_empty()
        });
        let got = std::fs::read_to_string(&out).unwrap();
        assert_eq!(got.trim_end(), dir.to_string_lossy(), "{name}");
    }
    assert!(!env.root.path().join("home/pwd.out").exists());
}

#[test]
fn f8_env_and_arguments_ending_in_a_semicolon_survive() {
    let env = Env::with_config(
        "[tools.semi]\ncommand = \"/bin/sh\"\n\
         args = [\"-c\", \"printf '%s|%s|%s|%s' \\\"$FOO\\\" \\\"$1\\\" \\\"$2\\\" \\\"$3\\\" > semi.out; exec sleep 60\", \"arg0\", \"mid;dle\", \"x\\\\;\", \"last;\"]\n\
         env = { FOO = \"bar;\" }\n",
    );
    let dir = env.work.join("semi;");
    std::fs::create_dir_all(&dir).unwrap();
    env.run(&["add", &dir.to_string_lossy(), "-t", "semi", "-c", "semi"]);
    env.run(&["session", "start", "semi"]);
    let out = dir.join("semi.out");
    wait_until("semi.out", secs(20), || {
        std::fs::read_to_string(&out).is_ok_and(|s| !s.is_empty())
    });
    assert_eq!(
        std::fs::read_to_string(&out).unwrap(),
        "bar;|mid;dle|x\\;|last;"
    );
}

// ----- finding 9: a shell the user closed is not "meant to be running" -------

#[test]
fn f9_a_shell_closed_after_a_failed_command_is_not_recovered() {
    let env = Env::with_config(
        "[tools.job]\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"sleep 1; exit 4\"]\n",
    );
    start_shells(&env, &["sh"]);
    env.run(&["session", "send", "sh", "false; exit $?"]);
    wait_until("the shell's death", secs(20), || {
        env.run(&["list"]);
        !deaths(&env, "sh").is_empty()
    });
    let d = &deaths(&env, "sh")[0];
    assert_eq!(d["cause"], "exit_code");
    assert_eq!(d["exit_status"], 1);
    assert_eq!(env.show("sh")["desired_running"], false);
    // a tool (not a shell) failing is still meant to be running
    let work = env.work.to_string_lossy().into_owned();
    env.run(&["add", &work, "-t", "job", "-c", "job"]);
    env.run(&["session", "start", "job"]);
    wait_until("the job's death", secs(20), || {
        env.run(&["list"]);
        !deaths(&env, "job").is_empty()
    });
    assert_eq!(env.show("job")["desired_running"], true);
    let r = env.json(&["recover", "--dry-run"]);
    let titles: Vec<&str> = r["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["title"].as_str().unwrap())
        .collect();
    assert_eq!(titles, vec!["job"]);
}

// ----- finding 10/11: reaping is guarded and retried ------------------------

#[test]
fn f10_reaping_never_kills_a_live_pane() {
    let env = Env::new();
    start_shells(&env, &["live"]);
    let name = tmux_name(&env, "live");
    let pane = env.pane_ids(&name)[0].clone();
    env.ctx().tmux.kill_panes(&[pane.as_str()]).unwrap();
    assert!(env.tmux_has(&name), "a live pane was reaped");
    assert_eq!(env.pane_ids(&name), vec![pane]);
}

#[test]
fn f11_a_dead_pane_whose_end_was_recorded_is_reaped_by_a_later_pass() {
    let env = Env::new();
    start_shells(&env, &["sh"]);
    let name = tmux_name(&env, "sh");
    let id = id_of(&env.show("sh"));
    // as if a pass had recorded the end but its reap failed
    env.db()
        .conn()
        .execute(
            "UPDATE sessions SET ended_gen = launch_gen, status = 'error', \
             status_source = 'tmux' WHERE id = ?1",
            [&id],
        )
        .unwrap();
    env.tmux(&["send-keys", "-t", &format!("={name}:"), "exit 3", "Enter"]);
    wait_until("the pane to die", secs(20), || {
        env.pane_format(&name, "#{pane_dead}") == "1"
    });
    wait_until("the dead pane to be reaped", secs(20), || {
        env.run(&["list"]);
        !env.tmux_has(&name)
    });
}

// ----- finding 12: hooks are bounded and never migrate ----------------------

#[test]
fn f12_a_hook_against_a_locked_database_returns_quickly_and_silently() {
    let env = Env::new();
    let work = env.work.to_string_lossy().into_owned();
    let s = env.json(&["add", &work, "-t", "h", "-c", "claude"]);
    let id = id_of(&s);
    let db = env.data_dir().join("agent-swarm.db");
    let locker = rusqlite::Connection::open(&db).unwrap();
    locker.execute_batch("BEGIN EXCLUSIVE;").unwrap();
    let t = Instant::now();
    let o = env.hook("Stop", &id, r#"{"last_assistant_message":"x"}"#);
    let took = t.elapsed();
    locker.execute_batch("ROLLBACK;").unwrap();
    assert!(o.status.success());
    assert!(o.stdout.is_empty());
    assert!(
        o.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
    assert!(took < secs(4), "hook blocked for {took:?}");
}

/// The previous release's schema (v2), as in tests/lifecycle.rs.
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
fn f12_hooks_never_migrate_or_touch_other_schema_versions() {
    let env = Env::new();
    let db = env.data_dir().join("agent-swarm.db");
    let id = "11111111-0000-4000-8000-0000000000aa";
    {
        let c = rusqlite::Connection::open(&db).unwrap();
        c.execute_batch(V2_SCHEMA).unwrap();
        c.execute(
            "INSERT INTO sessions (id, title, path, tool, status, status_source, \
             status_updated_at, tmux_session, created_at, launch_gen) \
             VALUES (?1, 'old', '/tmp', 'claude', 'idle', 'hook', 1, 'as-111111110000', 1, 1)",
            [id],
        )
        .unwrap();
    }
    let version = || -> i64 {
        rusqlite::Connection::open(&db)
            .unwrap()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap()
    };
    let status = || -> String {
        rusqlite::Connection::open(&db)
            .unwrap()
            .query_row("SELECT status FROM sessions WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .unwrap()
    };
    // an older store: the hook leaves it alone (the next command migrates)
    let o = env.hook("UserPromptSubmit", id, "{}");
    assert!(o.status.success() && o.stdout.is_empty());
    assert_eq!(version(), 2, "a hook migrated the database");
    assert_eq!(status(), "idle");
    // a newer store: untouched as well
    rusqlite::Connection::open(&db)
        .unwrap()
        .pragma_update(None, "user_version", 99)
        .unwrap();
    let o = env.hook("UserPromptSubmit", id, "{}");
    assert!(o.status.success() && o.stdout.is_empty());
    assert_eq!(version(), 99);
    assert_eq!(status(), "idle");
}

// ----- finding 13: gc never deletes a live session's runtime dir ------------

#[test]
fn f13_gc_racing_new_sessions_never_removes_their_runtime_dirs() {
    let env = Env::new();
    let ctx = env.ctx();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let gc = {
        let ctx = env.ctx();
        let stop = stop.clone();
        std::thread::spawn(move || {
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                agent_swarm::core::gc::run(
                    &ctx,
                    agent_swarm::core::gc::GcOptions {
                        dry_run: false,
                        tmux: false,
                    },
                )
                .unwrap();
            }
        })
    };
    let mut ids = Vec::new();
    for i in 0..150 {
        let s = ctx
            .add_session(agent_swarm::core::NewSession {
                path: env.work.clone(),
                title: Some(format!("s{i}")),
                no_parent: true,
                ..Default::default()
            })
            .unwrap();
        let dir = ctx.paths.session_runtime_dir(&s.id);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("identity.md"), "x").unwrap();
        ids.push(s.id);
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    gc.join().unwrap();
    for id in &ids {
        assert!(
            ctx.paths
                .session_runtime_dir(id)
                .join("identity.md")
                .exists(),
            "gc removed the runtime dir of live session {id}"
        );
    }
}

// ----- finding 16: private files ---------------------------------------------

#[test]
fn f16_runtime_files_and_the_database_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let env = Env::new();
    let work = env.work.to_string_lossy().into_owned();
    env.run(&["launch", &work, "-t", "c", "-c", "claude"]);
    let id = id_of(&env.show("c"));
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    let data = env.data_dir();
    for d in [data.join("runtime"), data.join("runtime").join(&id)] {
        assert_eq!(mode(&d) & 0o077, 0, "{} is {:o}", d.display(), mode(&d));
    }
    for e in std::fs::read_dir(data.join("runtime").join(&id)).unwrap() {
        let p = e.unwrap().path();
        assert_eq!(mode(&p) & 0o077, 0, "{} is {:o}", p.display(), mode(&p));
    }
    assert_eq!(mode(&data.join("agent-swarm.db")) & 0o077, 0);
    assert_eq!(mode(&data.join("tmux.conf")) & 0o077, 0);
    let logs = env.root.path().join("cache/logs");
    if logs.exists() {
        assert_eq!(mode(&logs) & 0o077, 0);
    }
}

// ----- finding 17: a closed stdout is not a panic ----------------------------

#[test]
fn f17_a_closed_stdout_ends_quietly() {
    let env = Env::new();
    for args in [&["version"][..], &["completion", "bash"], &["list"]] {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let o = env.cmd().args(args).stdout(writer).output().unwrap();
        let err = String::from_utf8_lossy(&o.stderr);
        assert!(!err.contains("panicked"), "{args:?}: {err}");
        use std::os::unix::process::ExitStatusExt;
        assert!(
            o.status.success() || o.status.signal() == Some(13),
            "{args:?}: {:?}",
            o.status
        );
    }
}

// ----- finding 19 and others found while testing ------------------------------

#[test]
fn f19_a_relative_data_dir_still_reaches_the_hooks() {
    let env = Env::new();
    let work = env.work.to_string_lossy().into_owned();
    // relative to the CLI's cwd (the test root), not to the session's cwd
    let out = env
        .cmd()
        .current_dir(env.root.path())
        .env("AGENT_SWARM_DATA_DIR", "data")
        .args(["launch", &work, "-t", "rel", "-c", "claude"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    env.wait_status("rel", "idle", secs(20));
}

#[test]
fn a_late_session_start_hook_of_an_ended_launch_does_not_record_it_twice() {
    let env = Env::new();
    let work = env.work.to_string_lossy().into_owned();
    let s = env.json(&["add", &work, "-t", "late", "-c", "claude"]);
    let id = id_of(&s);
    // gen 1 ran and its end was recorded
    env.db()
        .conn()
        .execute(
            "UPDATE sessions SET launch_gen = 1, ended_gen = 0, status = 'idle', \
             status_source = 'hook', started_at = 1 WHERE id = ?1",
            [&id],
        )
        .unwrap();
    env.run(&["list"]);
    assert_eq!(deaths(&env, "late").len(), 1);
    // the dead process's SessionStart hook lands late
    let o = env
        .cmd()
        .args([
            "hook",
            "SessionStart",
            "--session",
            &id,
            "--gen",
            "1",
            "--data-dir",
        ])
        .arg(env.data_dir())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(o.status.success());
    env.run(&["list"]);
    env.run(&["list"]);
    assert_eq!(deaths(&env, "late").len(), 1, "{:#}", env.show("late"));
    assert_ne!(env.show("late")["status"], "idle");
}

// ----- finding 10 (pane ids of another session) and 19 (paste buffers) ------

#[test]
fn f10_a_dead_pane_of_another_session_is_never_reaped_for_this_one() {
    let env = Env::new();
    start_shells(&env, &["a", "b"]);
    let a = tmux_name(&env, "a");
    let b = tmux_name(&env, "b");
    let pb = env.pane_ids(&b)[0].clone();
    env.tmux(&["send-keys", "-t", &format!("={b}:"), "exit 5", "Enter"]);
    wait_until("b's pane to die", secs(20), || {
        env.pane_format(&b, "#{pane_dead}") == "1"
    });
    // b's dead pane id, but claimed for session a: left alone
    env.ctx()
        .tmux
        .kill_dead_panes(&[(pb.as_str(), Some(a.as_str()))])
        .unwrap();
    assert!(env.tmux_has(&b));
    env.ctx()
        .tmux
        .kill_dead_panes(&[(pb.as_str(), Some(b.as_str()))])
        .unwrap();
    wait_until("b reaped", secs(10), || !env.tmux_has(&b));
}

#[test]
fn f19_concurrent_sends_from_one_process_never_mix_buffers() {
    let env = Env::new();
    let work = env.work.to_string_lossy().into_owned();
    let n = 4;
    let mut outs = Vec::new();
    for i in 0..n {
        let out = env.root.path().join(format!("cat-{i}.out"));
        let cfg_tool = format!("cat{i}");
        env.set_tmux_option(""); // keep the config parseable
        let p = env.root.path().join("config/config.toml");
        let mut text = std::fs::read_to_string(&p).unwrap();
        text.push_str(&format!(
            "\n[tools.{cfg_tool}]\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"exec cat > '{}'\"]\n",
            out.display()
        ));
        std::fs::write(&p, text).unwrap();
        env.run(&["add", &work, "-t", &format!("c{i}"), "-c", &cfg_tool]);
        env.run(&["session", "start", &format!("c{i}")]);
        outs.push(out);
    }
    let ctx = env.ctx();
    let names: Vec<String> = (0..n).map(|i| tmux_name(&env, &format!("c{i}"))).collect();
    wait_until("the panes", secs(20), || {
        names.iter().all(|nm| env.pane_ids(nm).len() == 1)
    });
    let per = 15;
    let handles: Vec<_> = names
        .iter()
        .enumerate()
        .map(|(i, nm)| {
            let t = ctx.tmux.clone();
            let nm = nm.clone();
            std::thread::spawn(move || {
                for k in 0..per {
                    t.send_text(&nm, &format!("s{i}-m{k}"), true, Duration::ZERO)
                        .unwrap();
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    for (i, out) in outs.iter().enumerate() {
        let want: String = (0..per).map(|k| format!("s{i}-m{k}\n")).collect();
        wait_until(&format!("all of s{i}"), secs(20), || {
            std::fs::read_to_string(out).unwrap_or_default().len() >= want.len()
        });
        assert_eq!(std::fs::read_to_string(out).unwrap(), want, "session {i}");
    }
}
