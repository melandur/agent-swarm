//! The channel (`api serve`) end to end over the fake `ssh` (no network):
//! calls of a client made with `Ssh::with_channel` go through one
//! long-lived process there, and every way the channel can be missing or
//! break falls back to, or fails like, a call by itself.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;
#[path = "common/ssh.rs"]
mod ssh_fixture;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use agent_swarm::core::api::{self, GroupSelection};
use agent_swarm::core::hosts;
use agent_swarm::core::ssh::{Remote, Ssh, SshError};
use common::Env;
use ssh_fixture::{FakeSsh, ShortDir, q, write_script};

fn remote_env() -> Env {
    let r = Env::new();
    let w = r.work.to_string_lossy().into_owned();
    r.run(&["add", &w, "-t", "getaway", "-g", "herald"]);
    r.run(&["add", &w, "-t", "loose"]);
    r.run(&["session", "start", "getaway"]);
    r
}

fn nugget(bin: &str) -> Remote {
    Remote {
        name: "nugget".into(),
        dest: "nugget".into(),
        bin: bin.into(),
    }
}

/// `[ssh]` over `fake`, with the channel.
fn cfg(fake: &FakeSsh, command_timeout_ms: u64) -> agent_swarm::core::config::SshConfig {
    agent_swarm::core::config::SshConfig {
        channel: true,
        ..fake.ssh_config(command_timeout_ms)
    }
}

fn count(fake: &FakeSsh, needle: &str) -> usize {
    fake.calls().iter().filter(|c| c.contains(needle)).count()
}

/// A remote binary `~/bin/custom` that answers `api serve` itself with
/// `serve` (shell text, run after nothing else) and is the real one for
/// everything else.
fn custom(fake: &FakeSsh, serve: &str) -> Remote {
    let path = fake.remote_bin.with_file_name("custom");
    write_script(
        &path,
        &format!(
            "#!/bin/sh\n[ \"$1\" = \"--probe\" ] && exit 0\n\
             if [ \"$1 $2\" = \"api serve\" ]; then\n{serve}\nfi\n\
             exec {} \"$@\"\n",
            q(&fake.remote_bin.to_string_lossy())
        ),
    );
    nugget("~/bin/custom")
}

const HELLO: &str = "printf '@agent-swarm-serve@ {\"serve\":1,\"version\":\"t\"}\\n'";

#[test]
fn calls_go_over_one_channel_and_give_what_a_call_by_itself_gives() {
    let remote = remote_env();
    let fake = FakeSsh::new(&remote);
    let rt = ShortDir::new();
    let plain = Ssh::new(&cfg(&fake, 20_000), rt.path());
    let ssh = plain.clone().with_channel();
    let host = nugget("~/bin/agent-swarm");

    // not connected: refused without running ssh at all
    assert!(matches!(
        api::fetch(&ssh, &host, &GroupSelection::All),
        Err(SshError::NotConnected(_))
    ));
    assert!(fake.calls().is_empty());
    assert!(!ssh.channel_open(&host));

    ssh.connect(&host, false).unwrap();
    let direct = api::fetch(&plain, &host, &GroupSelection::All).unwrap();
    assert_eq!(count(&fake, "api snapshot"), 1);

    for _ in 0..5 {
        let s = api::fetch(&ssh, &host, &GroupSelection::All).unwrap();
        assert_eq!(s.sessions, direct.sessions);
        assert_eq!(s.all_groups, direct.all_groups);
        assert!(s.error.is_none(), "{s:?}");
    }
    let s = api::fetch(&ssh, &host, &GroupSelection::Groups(vec!["herald".into()])).unwrap();
    assert_eq!(s.sessions.len(), 1);
    assert!(ssh.channel_open(&host));
    // one ssh call opened the channel; no fetch was a call of its own
    assert_eq!(count(&fake, "api serve"), 1, "{:?}", fake.calls());
    assert_eq!(count(&fake, "api snapshot"), 1, "{:?}", fake.calls());
    // the channel's client passed the guard
    let opened = fake
        .calls()
        .into_iter()
        .find(|c| c.contains("api serve"))
        .unwrap();
    assert!(
        opened.contains("-o ControlMaster=no -o ProxyCommand=false -o BatchMode=yes -F "),
        "{opened}"
    );
    assert!(opened.contains(" -T -- nugget "), "{opened}");

    // a preview, and an error of the command there, come through as they
    // are
    let text = hosts::session_output(&ssh, &host, "getaway", 5);
    assert!(text.is_ok(), "{text:?}");
    let e = hosts::session_output(&ssh, &host, "loose", 5).unwrap_err();
    assert!(matches!(e, SshError::NotRunning { .. }), "{e:?}");
    let out = ssh
        .run(
            &host,
            &["session".into(), "show".into(), "nope".into()],
            None,
            None,
        )
        .unwrap();
    assert_eq!(out.code, Some(1));
    assert!(out.stderr.contains("nope"), "{out:?}");
    assert_eq!(count(&fake, "api serve"), 1);
    assert_eq!(count(&fake, "session"), 0, "{:?}", fake.calls());

    // a client without the channel in the same process does not use it
    api::fetch(&plain, &host, &GroupSelection::All).unwrap();
    assert_eq!(count(&fake, "api snapshot"), 2);

    // disconnect ends the channel; then it is "not connected" again
    assert!(ssh.disconnect(&host).unwrap());
    assert!(!ssh.channel_open(&host));
    assert!(matches!(
        api::fetch(&ssh, &host, &GroupSelection::All),
        Err(SshError::NotConnected(_))
    ));
}

#[test]
fn many_callers_at_once_share_the_channel() {
    let remote = remote_env();
    let fake = FakeSsh::new(&remote);
    let rt = ShortDir::new();
    let ssh = Ssh::new(&cfg(&fake, 30_000), rt.path()).with_channel();
    let host = nugget("~/bin/agent-swarm");
    ssh.connect(&host, false).unwrap();
    // (opened first: a call that finds it being opened runs by itself)
    api::fetch(&ssh, &host, &GroupSelection::All).unwrap();
    let threads: Vec<_> = (0..12)
        .map(|_| {
            let (ssh, host) = (ssh.clone(), host.clone());
            std::thread::spawn(move || {
                (0..4)
                    .map(|_| {
                        api::fetch(&ssh, &host, &GroupSelection::All)
                            .unwrap()
                            .sessions
                            .len()
                    })
                    .collect::<Vec<_>>()
            })
        })
        .collect();
    for t in threads {
        assert_eq!(t.join().unwrap(), [2, 2, 2, 2]);
    }
    assert_eq!(count(&fake, "api serve"), 1);
    assert_eq!(count(&fake, "api snapshot"), 0, "{:?}", fake.calls());
    ssh.close_channels();
    assert!(!ssh.channel_open(&host));
}

#[test]
fn calls_that_find_the_channel_being_opened_run_by_themselves() {
    let remote = remote_env();
    let fake = FakeSsh::new(&remote);
    let rt = ShortDir::new();
    let ssh = Ssh::new(&cfg(&fake, 30_000), rt.path()).with_channel();
    // the hello comes late
    let host = custom(
        &fake,
        &format!(
            "sleep 1; exec {} api serve",
            q(&fake.remote_bin.to_string_lossy())
        ),
    );
    ssh.connect(&host, false).unwrap();
    let first = {
        let (ssh, host) = (ssh.clone(), host.clone());
        std::thread::spawn(move || api::fetch(&ssh, &host, &GroupSelection::All).map(|_| ()))
    };
    common::wait_until("the channel's client runs", common::secs(10), || {
        count(&fake, "api serve") == 1
    });
    let start = Instant::now();
    api::fetch(&ssh, &host, &GroupSelection::All).unwrap();
    assert!(
        start.elapsed() < Duration::from_millis(900),
        "{:?}",
        start.elapsed()
    );
    assert_eq!(count(&fake, "api snapshot"), 1);
    first.join().unwrap().unwrap();
    ssh.close_channels();
}

#[test]
fn a_shell_that_prints_before_the_hello_does_not_break_the_channel() {
    let remote = remote_env();
    let fake = FakeSsh::new(&remote);
    let rt = ShortDir::new();
    let ssh = Ssh::new(&cfg(&fake, 20_000), rt.path()).with_channel();
    let host = nugget("~/bin/agent-swarm");
    ssh.connect(&host, false).unwrap();
    fake.set("noise", true);
    for _ in 0..3 {
        assert_eq!(
            api::fetch(&ssh, &host, &GroupSelection::All)
                .unwrap()
                .sessions
                .len(),
            2
        );
    }
    assert_eq!(count(&fake, "api serve"), 1);
    assert_eq!(count(&fake, "api snapshot"), 0);
    ssh.close_channels();
}

#[test]
fn an_agent_swarm_there_without_api_serve_is_called_as_before() {
    let remote = remote_env();
    let fake = FakeSsh::new(&remote);
    let rt = ShortDir::new();
    let ssh = Ssh::new(&cfg(&fake, 20_000), rt.path()).with_channel();
    let host = custom(
        &fake,
        "echo \"error: unrecognized subcommand 'serve'\" >&2; exit 2",
    );
    ssh.connect(&host, false).unwrap();
    for _ in 0..4 {
        assert_eq!(
            api::fetch(&ssh, &host, &GroupSelection::All)
                .unwrap()
                .sessions
                .len(),
            2
        );
    }
    assert!(!ssh.channel_open(&host));
    // asked once, not at every call
    assert_eq!(count(&fake, "api serve"), 1, "{:?}", fake.calls());
    assert_eq!(count(&fake, "api snapshot"), 4);
}

#[test]
fn another_channel_format_is_not_used() {
    let remote = remote_env();
    let fake = FakeSsh::new(&remote);
    let rt = ShortDir::new();
    let ssh = Ssh::new(&cfg(&fake, 20_000), rt.path()).with_channel();
    let host = custom(
        &fake,
        "printf '@agent-swarm-serve@ {\"serve\":99}\\n'; exec cat >/dev/null",
    );
    ssh.connect(&host, false).unwrap();
    for _ in 0..2 {
        api::fetch(&ssh, &host, &GroupSelection::All).unwrap();
    }
    assert!(!ssh.channel_open(&host));
    assert_eq!(count(&fake, "api serve"), 1);
    assert_eq!(count(&fake, "api snapshot"), 2);
}

#[test]
fn a_channel_that_never_says_hello_costs_the_call_its_time_limit_once() {
    let remote = remote_env();
    let fake = FakeSsh::new(&remote);
    let rt = ShortDir::new();
    let ssh = Ssh::new(&cfg(&fake, 600), rt.path()).with_channel();
    let host = custom(&fake, "exec cat >/dev/null");
    ssh.connect(&host, false).unwrap();
    let start = Instant::now();
    let e = ssh
        .try_run(&host, &["api".into(), "snapshot".into()], None, None)
        .unwrap_err();
    assert!(
        matches!(e.error, SshError::Timeout { ms: 600, .. }),
        "{:?}",
        e.error
    );
    assert!(!e.started, "nothing was sent");
    assert!(start.elapsed() < Duration::from_secs(5));
    // the next calls do not wait for it again
    let start = Instant::now();
    api::fetch(&ssh, &host, &GroupSelection::All).unwrap();
    assert!(
        start.elapsed() < Duration::from_millis(550),
        "{:?}",
        start.elapsed()
    );
    assert_eq!(count(&fake, "api serve"), 1);
}

#[test]
fn a_call_without_an_answer_times_out_as_one_that_may_have_run() {
    let remote = remote_env();
    let fake = FakeSsh::new(&remote);
    let rt = ShortDir::new();
    let ssh = Ssh::new(&cfg(&fake, 500), rt.path()).with_channel();
    let host = custom(&fake, &format!("{HELLO}; exec cat >/dev/null"));
    ssh.connect(&host, false).unwrap();
    let start = Instant::now();
    let e = ssh
        .try_run(&host, &["api".into(), "snapshot".into()], None, None)
        .unwrap_err();
    assert!(
        matches!(
            &e.error,
            SshError::Timeout {
                op: "run",
                ms: 500,
                ..
            }
        ),
        "{:?}",
        e.error
    );
    assert!(e.started);
    assert!(start.elapsed() < Duration::from_secs(5));
    // that channel is not used again; the next call runs by itself
    assert!(!ssh.channel_open(&host));
    api::fetch(&ssh, &host, &GroupSelection::All).unwrap();
    assert_eq!(count(&fake, "api serve"), 1);
    assert_eq!(count(&fake, "api snapshot"), 1);
}

#[test]
fn a_channel_that_ends_before_the_answer_fails_that_call_only() {
    let remote = remote_env();
    let fake = FakeSsh::new(&remote);
    let rt = ShortDir::new();
    let ssh = Ssh::new(&cfg(&fake, 20_000), rt.path()).with_channel();
    let host = custom(
        &fake,
        &format!("{HELLO}; read line; echo 'it broke' >&2; exit 3"),
    );
    ssh.connect(&host, false).unwrap();
    let e = ssh
        .try_run(&host, &["api".into(), "snapshot".into()], None, None)
        .unwrap_err();
    assert!(e.started, "it may have run");
    match &e.error {
        SshError::Failed { stderr, .. } => {
            assert!(stderr.contains("closed before the answer"), "{stderr}");
            assert!(stderr.contains("it broke"), "{stderr}");
        }
        other => panic!("{other:?}"),
    }
    // still connected, and the next call works (by itself)
    assert!(ssh.connected(&host));
    api::fetch(&ssh, &host, &GroupSelection::All).unwrap();
    assert_eq!(count(&fake, "api serve"), 1);
}

#[test]
fn a_refused_request_runs_by_itself() {
    let remote = remote_env();
    let fake = FakeSsh::new(&remote);
    let rt = ShortDir::new();
    let ssh = Ssh::new(&cfg(&fake, 20_000), rt.path()).with_channel();
    // answers every request "busy" (ids 1, 2, ... in order)
    let host = custom(
        &fake,
        &format!(
            "{HELLO}; n=1; while read line; do \
             printf '@agent-swarm-serve@ {{\"id\":%s,\"refused\":\"busy\"}}\\n' \"$n\"; n=$((n+1)); done; exit 0"
        ),
    );
    ssh.connect(&host, false).unwrap();
    for _ in 0..3 {
        assert_eq!(
            api::fetch(&ssh, &host, &GroupSelection::All)
                .unwrap()
                .sessions
                .len(),
            2
        );
    }
    assert!(ssh.channel_open(&host), "a busy channel stays");
    assert_eq!(count(&fake, "api serve"), 1);
    assert_eq!(count(&fake, "api snapshot"), 3);
    ssh.close_channels();
}

#[test]
fn a_cancelled_client_does_not_wait() {
    let remote = remote_env();
    let fake = FakeSsh::new(&remote);
    let rt = ShortDir::new();
    let stop = Arc::new(AtomicBool::new(false));
    let ssh = Ssh::new(&cfg(&fake, 20_000), rt.path())
        .with_cancel(Arc::clone(&stop))
        .with_channel();
    let host = custom(&fake, &format!("{HELLO}; exec cat >/dev/null"));
    ssh.connect(&host, false).unwrap();
    let waiting = {
        let (ssh, host) = (ssh.clone(), host.clone());
        std::thread::spawn(move || {
            ssh.try_run(&host, &["api".into(), "snapshot".into()], None, None)
        })
    };
    common::wait_until("the channel is open", common::secs(10), || {
        ssh.channel_open(&host)
    });
    std::thread::sleep(Duration::from_millis(100));
    let start = Instant::now();
    stop.store(true, Ordering::SeqCst);
    let e = waiting.join().unwrap().unwrap_err();
    assert!(
        matches!(e.error, SshError::Cancelled { .. }),
        "{:?}",
        e.error
    );
    assert!(start.elapsed() < Duration::from_secs(2));
    // and no new call starts
    let e = ssh
        .try_run(&host, &["api".into(), "snapshot".into()], None, None)
        .unwrap_err();
    assert!(
        matches!(e.error, SshError::Cancelled { .. }),
        "{:?}",
        e.error
    );
    ssh.close_channels();
    assert!(!ssh.channel_open(&host));
}

#[test]
fn closing_the_channels_ends_the_process_there() {
    let remote = remote_env();
    let fake = FakeSsh::new(&remote);
    let rt = ShortDir::new();
    let ssh = Ssh::new(&cfg(&fake, 20_000), rt.path()).with_channel();
    let pidfile = fake.dir.path().join("serve.pid");
    let host = custom(
        &fake,
        &format!(
            "echo $$ > {}; exec {} api serve",
            q(&pidfile.to_string_lossy()),
            q(&fake.remote_bin.to_string_lossy())
        ),
    );
    ssh.connect(&host, false).unwrap();
    api::fetch(&ssh, &host, &GroupSelection::All).unwrap();
    let pid: u32 = std::fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(common::process_alive(pid));
    ssh.close_channels();
    assert!(
        common::wait_gone(&[pid], common::secs(10)),
        "api serve stayed"
    );
}

/// A wrapper `~/bin/counted` that writes its first two arguments to the
/// file returned, one line per start, and then is the real one.
fn counted(fake: &FakeSsh) -> (Remote, std::path::PathBuf) {
    let starts = fake.dir.path().join("starts");
    let path = fake.remote_bin.with_file_name("counted");
    write_script(
        &path,
        &format!(
            "#!/bin/sh\n[ \"$1\" = \"--probe\" ] && exit 0\necho \"$1 $2\" >> {}\nexec {} \"$@\"\n",
            q(&starts.to_string_lossy()),
            q(&fake.remote_bin.to_string_lossy())
        ),
    );
    (nugget("~/bin/counted"), starts)
}

#[test]
fn each_call_runs_the_program_by_the_path_this_machine_names_it() {
    let remote = remote_env();
    let fake = FakeSsh::new(&remote);
    let rt = ShortDir::new();
    let ssh = Ssh::new(&cfg(&fake, 20_000), rt.path()).with_channel();
    let (host, starts) = counted(&fake);
    ssh.connect(&host, false).unwrap();
    for _ in 0..3 {
        let out = ssh
            .run(&host, &["group".into(), "list".into()], None, None)
            .unwrap();
        assert_eq!(out.code, Some(0), "{out:?}");
        assert!(out.stdout.contains("herald"), "{out:?}");
    }
    assert_eq!(count(&fake, "api serve --self"), 1, "{:?}", fake.calls());
    // the wrapper ran for the channel and for each call over it
    let got = std::fs::read_to_string(&starts).unwrap();
    assert_eq!(
        got.lines().collect::<Vec<_>>(),
        ["api serve", "group list", "group list", "group list"]
    );
    ssh.close_channels();
}

#[test]
fn snapshots_are_answered_by_the_serving_process_itself() {
    let remote = remote_env();
    let fake = FakeSsh::new(&remote);
    let rt = ShortDir::new();
    let plain = Ssh::new(&cfg(&fake, 20_000), rt.path());
    let ssh = plain.clone().with_channel();
    let (host, starts) = counted(&fake);
    ssh.connect(&host, false).unwrap();
    let herald = GroupSelection::Groups(vec!["herald".into()]);
    for sel in [&GroupSelection::All, &herald, &GroupSelection::Nothing] {
        let by_itself = api::fetch(&plain, &host, sel).unwrap();
        let inside = api::fetch(&ssh, &host, sel).unwrap();
        assert_eq!(inside.sessions, by_itself.sessions);
        assert_eq!(inside.groups, by_itself.groups);
        assert_eq!(inside.all_groups, by_itself.all_groups);
        // (all of the panes but the time each was taken at)
        assert_eq!(
            inside
                .panes
                .clone()
                .map(|p| (p.sessions, p.server_pid, p.server_start)),
            by_itself
                .panes
                .map(|p| (p.sessions, p.server_pid, p.server_start))
        );
        assert_eq!(inside.deaths, by_itself.deaths);
        assert_eq!(inside.recover, by_itself.recover);
        assert_eq!(inside.config, by_itself.config);
        assert_eq!(inside.version, by_itself.version);
        assert!(
            inside.error.is_none() && inside.tmux_error.is_none(),
            "{inside:?}"
        );
    }
    // no program was started for the three over the channel
    let started = |what: &str| {
        std::fs::read_to_string(&starts)
            .unwrap()
            .lines()
            .filter(|l| *l == what)
            .count()
    };
    assert_eq!(started("api snapshot"), 3, "only the calls by themselves");
    assert_eq!(started("api serve"), 1);

    // what changes there is seen by the next snapshot: a new session, a
    // session that ends
    let w = remote.work.to_string_lossy().into_owned();
    remote.run(&["add", &w, "-t", "newcomer", "-g", "herald"]);
    let s = api::fetch(&ssh, &host, &herald).unwrap();
    assert!(s.sessions.iter().any(|x| x.title == "newcomer"), "{s:?}");
    remote.run(&["session", "stop", "getaway"]);
    let s = api::fetch(&ssh, &host, &herald).unwrap();
    let getaway = s.sessions.iter().find(|x| x.title == "getaway").unwrap();
    assert_eq!(getaway.status.to_string(), "stopped");

    // a changed config there is read again
    let before = api::fetch(&ssh, &host, &GroupSelection::Nothing).unwrap();
    assert_eq!(before.config.default_tool, "shell");
    let file = remote.paths().config_file();
    let text = std::fs::read_to_string(&file).unwrap();
    std::fs::write(
        &file,
        text.replace("default_tool = \"shell\"", "default_tool = \"claude\""),
    )
    .unwrap();
    let after = api::fetch(&ssh, &host, &GroupSelection::Nothing).unwrap();
    assert_eq!(after.config.default_tool, "claude");
    // a config that cannot be read: the answer says so, as the command's
    std::fs::write(&file, "nonsense = 1\n").unwrap();
    let broken = api::fetch(&ssh, &host, &GroupSelection::All).unwrap();
    let e = broken.error.unwrap();
    assert!(e.contains("config error") && e.contains("nonsense"), "{e}");
    std::fs::write(&file, text).unwrap();
    let again = api::fetch(&ssh, &host, &GroupSelection::Nothing).unwrap();
    assert_eq!(again.config.default_tool, "shell");
    // another store at its path (the data restored, or removed): the next
    // snapshot reads that one, not the file that was open
    let db = remote.paths().db_file();
    for suffix in ["", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", db.display()));
    }
    let empty = api::fetch(&ssh, &host, &GroupSelection::All).unwrap();
    assert!(empty.error.is_none(), "{empty:?}");
    assert!(empty.sessions.is_empty(), "{:?}", empty.sessions);
    // options that are not a plain snapshot go to the command
    let out = ssh
        .run(
            &host,
            &[
                "api".into(),
                "snapshot".into(),
                "--all-groups".into(),
                "--group".into(),
                "x".into(),
            ],
            None,
            None,
        )
        .unwrap();
    assert_eq!(out.code, Some(2));
    assert!(out.stderr.contains("cannot be used with"), "{out:?}");
    assert_eq!(count(&fake, "api serve"), 1);
    ssh.close_channels();
}

#[test]
fn a_replaced_program_there_gets_a_new_channel_and_no_call_fails() {
    let remote = remote_env();
    let fake = FakeSsh::new(&remote);
    let rt = ShortDir::new();
    let ssh = Ssh::new(&cfg(&fake, 20_000), rt.path()).with_channel();
    let path = fake.remote_bin.with_file_name("updated");
    let wrapper = |mark: &str| {
        format!(
            "#!/bin/sh\n[ \"$1\" = \"--probe\" ] && exit 0\n# {mark}\nexec {} \"$@\"\n",
            q(&fake.remote_bin.to_string_lossy())
        )
    };
    write_script(&path, &wrapper("first"));
    let host = nugget("~/bin/updated");
    ssh.connect(&host, false).unwrap();
    api::fetch(&ssh, &host, &GroupSelection::All).unwrap();
    assert!(ssh.channel_open(&host));
    // as `host update`: a new file renamed over it
    let next = path.with_file_name("updated.new");
    write_script(&next, &wrapper("second, longer"));
    std::fs::rename(&next, &path).unwrap();
    for _ in 0..4 {
        assert_eq!(
            api::fetch(&ssh, &host, &GroupSelection::All)
                .unwrap()
                .sessions
                .len(),
            2
        );
    }
    // the first call after it ran by itself; a second channel carries the
    // rest
    assert_eq!(count(&fake, "api serve"), 2, "{:?}", fake.calls());
    assert_eq!(count(&fake, "api snapshot"), 1, "{:?}", fake.calls());
    assert!(ssh.channel_open(&host));
    ssh.close_channels();
}

#[test]
fn a_time_limit_reached_does_not_switch_the_channel_off() {
    let remote = remote_env();
    let fake = FakeSsh::new(&remote);
    let rt = ShortDir::new();
    let ssh = Ssh::new(&cfg(&fake, 20_000), rt.path()).with_channel();
    let host = nugget("~/bin/agent-swarm");
    ssh.connect(&host, false).unwrap();
    api::fetch(&ssh, &host, &GroupSelection::All).unwrap();
    // one call with a limit it cannot meet
    let e = ssh
        .try_run(
            &host,
            &["api".into(), "snapshot".into()],
            None,
            Some(Duration::from_nanos(1)),
        )
        .unwrap_err();
    assert!(matches!(e.error, SshError::Timeout { .. }), "{:?}", e.error);
    // the next calls open a new channel at once and use it
    for _ in 0..3 {
        api::fetch(&ssh, &host, &GroupSelection::All).unwrap();
    }
    assert_eq!(count(&fake, "api serve"), 2, "{:?}", fake.calls());
    assert_eq!(count(&fake, "api snapshot"), 0, "{:?}", fake.calls());
    ssh.close_channels();
}

#[test]
fn a_client_that_stays_after_its_output_ended_does_not_hold_the_call() {
    let remote = remote_env();
    let fake = FakeSsh::new(&remote);
    let rt = ShortDir::new();
    // an ssh client that, asked for the channel, closes its stdout and
    // stays (something it started holds it); the fake for everything else
    let stuck = fake.dir.path().join("stuck-ssh");
    write_script(
        &stuck,
        &format!(
            "#!/bin/sh\n[ \"$1\" = \"--probe\" ] && exit 0\n\
             case \"$*\" in *'api serve'*) exec >&-; n=0; while [ $n -lt 300 ]; do sleep 0.1; n=$((n+1)); done; exit 2 ;; esac\n\
             exec {} \"$@\"\n",
            q(&fake.binary.to_string_lossy())
        ),
    );
    let mut c = cfg(&fake, 8_000);
    c.binary = stuck.to_string_lossy().into_owned();
    let ssh = Ssh::new(&c, rt.path()).with_channel();
    let host = nugget("~/bin/agent-swarm");
    ssh.connect(&host, false).unwrap();
    let start = Instant::now();
    assert_eq!(
        api::fetch(&ssh, &host, &GroupSelection::All)
            .unwrap()
            .sessions
            .len(),
        2
    );
    assert!(
        start.elapsed() < Duration::from_secs(4),
        "{:?}",
        start.elapsed()
    );
    assert!(!ssh.channel_open(&host));
    // and that client was ended
    common::wait_until("the stuck client to end", common::secs(10), || {
        ssh_fixture::processes_with(&stuck.to_string_lossy()).is_empty()
    });
}

#[test]
fn a_channel_closed_while_it_is_being_opened_is_not_kept() {
    let remote = remote_env();
    let fake = FakeSsh::new(&remote);
    let rt = ShortDir::new();
    let ssh = Ssh::new(&cfg(&fake, 20_000), rt.path()).with_channel();
    let host = custom(
        &fake,
        &format!(
            "sleep 1; exec {} api serve",
            q(&fake.remote_bin.to_string_lossy())
        ),
    );
    ssh.connect(&host, false).unwrap();
    let opener = {
        let (ssh, host) = (ssh.clone(), host.clone());
        std::thread::spawn(move || api::fetch(&ssh, &host, &GroupSelection::All).map(|_| ()))
    };
    common::wait_until("the channel's client runs", common::secs(10), || {
        count(&fake, "api serve") == 1
    });
    ssh.close_channels();
    // a call meanwhile does not open a second one
    api::fetch(&ssh, &host, &GroupSelection::All).unwrap();
    assert_eq!(count(&fake, "api serve"), 1);
    // the opener's own call still answers (by itself), and what it opened
    // is not kept
    opener.join().unwrap().unwrap();
    assert!(!ssh.channel_open(&host));
    assert_eq!(count(&fake, "api serve"), 1);
}
