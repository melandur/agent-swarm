//! `api standby` at a real pty: the remote half of the TUI's attach kept
//! ready (`tui::standby`), run here on this machine with no ssh.

mod common;

use std::io::Read;
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

use agent_swarm::tui::standby::Standby;
use common::Env;

fn standby(env: &Env) -> Standby {
    let mut cmd = env.cmd();
    cmd.args(["api", "standby"]);
    let sb = Standby::spawn(cmd).expect("spawn");
    let end = Instant::now() + Duration::from_secs(20);
    while !sb.ready() {
        assert!(Instant::now() < end, "api standby never said it is ready");
        std::thread::sleep(Duration::from_millis(5));
    }
    sb
}

fn attach(sb: &mut Standby, id: &str) -> (Option<i32>, String) {
    let (_keep, input) = UnixStream::pair().expect("pair");
    let (output, mut ours) = UnixStream::pair().expect("pair");
    let end = sb.attach_with(id, &input, &output, false).expect("attach");
    drop(output);
    let mut text = String::new();
    let _ = ours.read_to_string(&mut text);
    (end.code, text + &end.stderr)
}

#[test]
fn a_session_that_is_not_running_is_refused_like_by_session_attach() {
    let env = Env::new();
    env.run(&["launch", "/tmp", "-t", "idle", "--tool", "shell"]);
    env.run(&["session", "stop", "idle"]);
    let mut sb = standby(&env);
    let (code, text) = attach(&mut sb, "idle");
    assert_eq!(code, Some(1), "{text}");
    assert!(text.contains("is not running"), "{text}");
}

#[test]
fn an_unknown_session_is_an_error() {
    let env = Env::new();
    let mut sb = standby(&env);
    let (code, text) = attach(&mut sb, "no-such-session");
    assert_eq!(code, Some(1), "{text}");
    assert!(!text.is_empty());
}

#[test]
fn it_attaches_to_a_running_session() {
    let env = Env::new();
    env.run(&["launch", "/tmp", "-t", "live", "--tool", "shell"]);
    let mut sb = standby(&env);
    let tmux = env.show("live")["tmux_session"]
        .as_str()
        .expect("name")
        .to_string();
    // (detach it from outside once the client is there)
    let (code, text) = {
        let env_tmux = |args: &[&str]| env.tmux(args);
        let name = tmux.as_str();
        std::thread::scope(|s| {
            let h = s.spawn(|| attach(&mut sb, "live"));
            let end = Instant::now() + Duration::from_secs(20);
            loop {
                let out = env_tmux(&["list-clients", "-t", name]);
                if !String::from_utf8_lossy(&out.stdout).trim().is_empty() {
                    break;
                }
                assert!(Instant::now() < end, "no client attached");
                std::thread::sleep(Duration::from_millis(20));
            }
            env_tmux(&["detach-client", "-s", name]);
            h.join().expect("join")
        })
    };
    assert_eq!(code, Some(0), "{text}");
}

#[test]
fn closing_the_terminal_while_it_waits_ends_it_quietly() {
    let env = Env::new();
    let sb = standby(&env);
    drop(sb);
}

#[test]
fn without_a_terminal_it_refuses() {
    let env = Env::new();
    let out = env.output(&["api", "standby"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("needs a terminal"));
}
