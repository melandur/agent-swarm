//! The machine watchers (`core::hosts`) against a real, private OpenSSH
//! server on 127.0.0.1 (`tests/common/ssh.rs`): what only real OpenSSH
//! shows. The workers' keep-alives hold a connection beyond `idle_exit_s`
//! while the consumer is suspended; a connection killed hard is reported
//! lost and no worker logs in again (the server counts the logins). The
//! test skips itself when the server cannot run here; no real machine and
//! no `~/.ssh` is used (`-F`).
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;
#[path = "common/ssh.rs"]
mod ssh_fixture;

use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use agent_swarm::core::Paths;
use agent_swarm::core::config::{Config, ConnectMode, HostConfig, HostGroups};
use agent_swarm::core::hosts::{HostCmd, HostEvent, HostEventKind, HostState, Hosts};
use agent_swarm::core::ssh::{Remote, Ssh};
use common::{Env, wait_until};
use ssh_fixture::{ShortDir, SshServer, processes_with, remote_wrapper, remote_wrapper_running};

const WAIT: Duration = Duration::from_secs(30);

fn alive(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .map(|s| !s.contains(") Z "))
        .unwrap_or(false)
}

#[test]
fn keep_alives_hold_the_connection_and_a_lost_one_is_not_reopened() {
    let Some(server) = SshServer::start() else {
        return;
    };
    let remote = Env::new();
    let w = remote.work.to_string_lossy().into_owned();
    remote.run(&["add", &w, "-t", "getaway", "-g", "herald"]);
    let bin = remote.root.path().join("home/bin/agent-swarm");
    remote_wrapper(&remote, &bin);
    let rt = ShortDir::new();
    let cache = tempfile::tempdir().unwrap();
    let mut config = Config {
        ssh: server.ssh_config(2),
        ..Config::default()
    };
    config.hosts.insert(
        "probe".into(),
        HostConfig {
            ssh: None,
            bin: bin.to_string_lossy().into_owned(),
            groups: Some(HostGroups::List(vec!["herald".into()])),
            connect: ConnectMode::Manual,
            interval_ms: 500,
        },
    );
    let paths = Paths {
        config_dir: cache.path().join("config"),
        data_dir: cache.path().join("data"),
        cache_dir: cache.path().join("cache"),
        runtime_dir: rt.path().to_path_buf(),
    };
    let ssh = Ssh::new(&config.ssh, rt.path());
    let host = Remote::from_config(&config, "probe").unwrap();

    let (tx, rx) = mpsc::channel::<HostEvent>();
    let tx = Mutex::new(tx);
    let hosts = Hosts::start(&config, &paths, move |e| {
        let _ = tx.lock().unwrap().send(e);
    })
    .unwrap();
    let mut seen = Vec::new();
    let mut wait = |what: &str, f: &dyn Fn(&HostEventKind) -> bool| {
        let deadline = Instant::now() + WAIT;
        loop {
            match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(e) => {
                    let hit = f(&e.kind);
                    seen.push(e);
                    if hit {
                        return;
                    }
                }
                Err(_) => panic!("never got {what}: {seen:#?}"),
            }
        }
    };
    wait("not connected", &|k| {
        *k == HostEventKind::State(HostState::NotConnected)
    });
    assert_eq!(server.logins(), 0, "nothing logs in by itself");
    hosts.send("probe", HostCmd::Connect);
    wait("connected", &|k| {
        *k == HostEventKind::State(HostState::Connected)
    });
    wait(
        "a snapshot",
        &|k| matches!(k, HostEventKind::Snapshot(f) if f.snapshot.sessions.len() == 1),
    );
    assert_eq!(server.logins(), 1);

    // suspended for three times idle_exit_s: the keep-alives hold it
    hosts.send("probe", HostCmd::Suspended(true));
    std::thread::sleep(Duration::from_secs(6));
    assert!(ssh.connected(&host), "the connection idled out");
    // (received after the suspension ended: not one fetched before it)
    let resumed_ms = agent_swarm::core::util::now_ms();
    hosts.send("probe", HostCmd::Suspended(false));
    wait(
        "a snapshot after the attach",
        &|k| matches!(k, HostEventKind::Snapshot(f) if f.received_ms >= resumed_ms),
    );

    // killed hard (a stale socket): lost, and nothing logs in again
    let pid = ssh.master_pid(&host).expect("master pid");
    assert!(
        Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .status()
            .unwrap()
            .success()
    );
    wait_until(
        "the killed connection to end",
        Duration::from_secs(5),
        || !alive(pid),
    );
    wait("lost", &|k| *k == HostEventKind::State(HostState::Lost));
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(server.logins(), 1, "a login after the loss");
    hosts.stop();
    assert_eq!(server.logins(), 1);
    // nothing of ours runs: no client, no connection
    let pattern = format!("{}/", rt.path().display());
    let left = processes_with(&pattern);
    assert!(left.is_empty(), "left running: {left:?}");
    drop(server);
}

/// An sshd session starts with an empty environment in the real home
/// directory. A coverage build run there through the wrapper must still
/// write its profile where the test run's own profiles go (the run's
/// `LLVM_PROFILE_FILE`, made absolute, or LLVM's default name next to the
/// run), never a `default_*.profraw` into the session's directory (77 of
/// them were once found in a real home directory).
#[test]
fn the_wrapper_keeps_coverage_profiles_out_of_the_session_directory() {
    let remote = Env::new();
    let dir = ShortDir::new();
    let wrapper = dir.path().join("agent-swarm");
    remote_wrapper_running(&remote, &wrapper, Path::new("/usr/bin/env"));
    let session_dir = tempfile::tempdir().unwrap();
    let o = Command::new(&wrapper)
        .env_clear()
        .current_dir(session_dir.path())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(o.status.success(), "{o:?}");
    let out = String::from_utf8(o.stdout).unwrap();
    let got = out
        .lines()
        .find_map(|l| l.strip_prefix("LLVM_PROFILE_FILE="))
        .unwrap_or_else(|| panic!("no LLVM_PROFILE_FILE where the wrapper runs:\n{out}"));
    let run_dir = std::env::current_dir().unwrap();
    let want = match std::env::var_os("LLVM_PROFILE_FILE").filter(|v| !v.is_empty()) {
        Some(own) => run_dir.join(own),
        None => run_dir.join("default_%m_%p.profraw"),
    };
    assert_eq!(Path::new(got), want);
}
