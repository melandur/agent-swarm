//! The snapshot API end to end, over the fake `ssh` (no network): two
//! private installations, one playing the remote machine. Also the hidden
//! `api snapshot` command itself.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;
#[path = "common/ssh.rs"]
mod ssh_fixture;

use std::time::{Duration, Instant};

use agent_swarm::core::api::{self, GroupSelection, MARKER, Snapshot};
use agent_swarm::core::ssh::{Check, Connected, Remote, Ssh, SshError};
use common::Env;
use ssh_fixture::{FakeSsh, ShortDir, q, write_script};

/// A remote with sessions in `herald`, `it's a group`, `other` and one
/// ungrouped; `getaway` (herald) is running.
fn remote_env() -> Env {
    let r = Env::new();
    let w = r.work.to_string_lossy().into_owned();
    r.run(&["add", &w, "-t", "getaway", "-g", "herald"]);
    r.run(&["add", &w, "-t", "shell", "-g", "herald"]);
    r.run(&["add", &w, "-t", "quoted", "-g", "it's a group"]);
    r.run(&["add", &w, "-t", "else", "-g", "other"]);
    r.run(&["add", &w, "-t", "loose"]);
    r.run(&["session", "start", "getaway"]);
    r
}

fn titles(s: &Snapshot) -> Vec<String> {
    let mut t: Vec<String> = s.sessions.iter().map(|s| s.title.clone()).collect();
    t.sort();
    t
}

fn sel(groups: &[&str]) -> GroupSelection {
    GroupSelection::Groups(groups.iter().map(|g| g.to_string()).collect())
}

fn nugget(bin: &str) -> Remote {
    Remote {
        name: "nugget".into(),
        dest: "nugget".into(),
        bin: bin.into(),
    }
}

/// The JSON of the one marker line in `stdout`.
fn answer(stdout: &str) -> Snapshot {
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 1, "exactly one line: {stdout}");
    let json = lines[0].strip_prefix(MARKER).expect("marker");
    api::decode("local", json).unwrap()
}

#[test]
fn api_snapshot_prints_one_marker_line_for_the_chosen_groups() {
    let env = remote_env();
    let s = answer(&env.run(&["api", "snapshot", "--group", "herald", "--group", ""]));
    assert_eq!(s.proto, api::PROTO);
    assert_eq!(s.version, env!("CARGO_PKG_VERSION"));
    assert!(s.error.is_none() && s.tmux_error.is_none(), "{s:?}");
    assert_eq!(titles(&s), ["getaway", "loose", "shell"]);
    assert_eq!(
        s.groups.iter().map(|g| g.name.as_str()).collect::<Vec<_>>(),
        ["herald"]
    );
    let getaway = s.sessions.iter().find(|x| x.title == "getaway").unwrap();
    let panes = s.panes.as_ref().unwrap();
    assert_eq!(
        panes.sessions.keys().collect::<Vec<_>>(),
        [&getaway.tmux_session],
        "only the chosen sessions' panes"
    );
    let mut groups: Vec<(String, usize)> = s
        .all_groups
        .iter()
        .map(|g| (g.name.clone(), g.sessions))
        .collect();
    groups.sort();
    assert_eq!(
        groups,
        [
            (String::new(), 1),
            ("herald".to_string(), 2),
            ("it's a group".to_string(), 1),
            ("other".to_string(), 1)
        ]
    );
    assert!(s.config.tools.contains(&"shell".to_string()));
    assert_eq!(s.config.default_tool, "shell");
    assert!(s.host.now_ms > 0 && s.pass_ms >= 0.0);

    // nothing chosen: only the list of groups
    let s = answer(&env.run(&["api", "snapshot"]));
    assert!(s.sessions.is_empty() && s.groups.is_empty() && s.deaths.is_empty());
    assert!(s.panes.unwrap().sessions.is_empty());
    assert_eq!(s.all_groups.len(), 4);
    // everything
    let s = answer(&env.run(&["api", "snapshot", "--all-groups"]));
    assert_eq!(s.sessions.len(), 5);
    // both is a usage error
    let err = env.run_fail(&["api", "snapshot", "--all-groups", "--group", "x"]);
    assert!(err.contains("cannot be used with"), "{err}");
    // hidden from the help
    let help = env.run(&["--help"]);
    assert!(!help.contains("api"), "{help}");
}

#[test]
fn api_snapshot_reports_a_broken_installation_in_its_answer() {
    let env = Env::new();
    std::fs::write(env.root.path().join("config/config.toml"), "nonsense = 1\n").unwrap();
    let o = env.output(&["api", "snapshot", "--all-groups"]);
    assert_eq!(o.status.code(), Some(1));
    let s = answer(&String::from_utf8_lossy(&o.stdout));
    let e = s.error.unwrap();
    assert!(e.contains("config error") && e.contains("nonsense"), "{e}");
    assert_eq!(s.proto, api::PROTO);
}

#[test]
fn snapshot_of_a_second_installation_over_the_fake_ssh() {
    let remote = remote_env();
    let fake = FakeSsh::new(&remote);
    let rt = ShortDir::new();
    let ssh = Ssh::new(&fake.ssh_config(20_000), rt.path());
    // `~/` is the remote's home
    let host = nugget("~/bin/agent-swarm");

    // not connected: refused without running ssh at all
    let e = api::fetch(&ssh, &host, &sel(&["herald"])).unwrap_err();
    assert!(
        matches!(&e, SshError::NotConnected(n) if n == "nugget"),
        "{e:?}"
    );
    assert!(e.to_string().contains("agent-swarm host connect nugget"));
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());

    assert_eq!(ssh.connect(&host, false).unwrap(), Connected::Opened);
    assert!(ssh.connected(&host));
    assert_eq!(ssh.connect(&host, false).unwrap(), Connected::AlreadyOpen);

    let s = api::fetch(&ssh, &host, &sel(&["herald", "it's a group"])).unwrap();
    assert_eq!(titles(&s), ["getaway", "quoted", "shell"]);
    assert!(s.error.is_none(), "{s:?}");
    // the remote's own data, not the viewer's
    assert_eq!(s.config.default_tool, "shell");
    let s = api::fetch(&ssh, &host, &sel(&[""])).unwrap();
    assert_eq!(titles(&s), ["loose"]);
    let s = api::fetch(&ssh, &host, &GroupSelection::Nothing).unwrap();
    assert!(s.sessions.is_empty());
    assert_eq!(s.all_groups.len(), 4);
    let s = api::fetch(&ssh, &host, &GroupSelection::All).unwrap();
    assert_eq!(s.sessions.len(), 5);

    // every call went through the guard and the private config
    let calls = fake.calls();
    let runs: Vec<&String> = calls
        .iter()
        .filter(|c| c.contains("api snapshot"))
        .collect();
    assert_eq!(runs.len(), 4, "{calls:?}");
    for c in runs {
        assert!(
            c.contains("-o ControlMaster=no -o ProxyCommand=false -o BatchMode=yes -F "),
            "{c}"
        );
        assert!(c.contains(" -T -- nugget "), "{c}");
    }

    // output before the marker (a chatty shell startup file) is ignored
    fake.set("noise", true);
    let s = api::fetch(&ssh, &host, &sel(&["herald"])).unwrap();
    assert_eq!(titles(&s), ["getaway", "shell"]);
    fake.set("noise", false);

    assert!(ssh.disconnect(&host).unwrap());
    assert!(!ssh.connected(&host));
    assert!(!ssh.disconnect(&host).unwrap());
    assert!(matches!(
        api::fetch(&ssh, &host, &sel(&["herald"])),
        Err(SshError::NotConnected(_))
    ));
}

#[test]
fn a_hanging_ssh_is_killed_by_the_hard_timeout() {
    let remote = Env::new();
    let fake = FakeSsh::new(&remote);
    let rt = ShortDir::new();
    let ssh = Ssh::new(&fake.ssh_config(700), rt.path());
    let host = nugget("~/bin/agent-swarm");
    ssh.connect(&host, false).unwrap();
    fake.set("hang", true);
    let start = Instant::now();
    let e = api::fetch(&ssh, &host, &GroupSelection::All).unwrap_err();
    assert!(
        matches!(
            e,
            SshError::Timeout {
                op: "run",
                ms: 700,
                ..
            }
        ),
        "{e:?}"
    );
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "{:?}",
        start.elapsed()
    );
    // a check that hangs is killed too: not connected, as far as we know
    assert!(!ssh.connected(&host));
    fake.set("hang", false);
    assert!(ssh.connected(&host));
}

/// What an error must look like.
type Expect = fn(&SshError) -> bool;

#[test]
fn what_the_remote_end_answers_wrong_is_named() {
    let remote = Env::new();
    let fake = FakeSsh::new(&remote);
    let rt = ShortDir::new();
    let ssh = Ssh::new(&fake.ssh_config(20_000), rt.path());
    let bins = tempfile::tempdir().unwrap();
    let script = |name: &str, body: &str| {
        let p = bins.path().join(name);
        write_script(
            &p,
            &format!("#!/bin/sh\n[ \"$1\" = \"--probe\" ] && exit 0\n{body}\n"),
        );
        p.to_string_lossy().into_owned()
    };
    let old = script(
        "old",
        "echo \"error: unrecognized subcommand 'api'\" >&2\necho \"Usage: agent-swarm [OPTIONS] [COMMAND]\" >&2\nexit 2",
    );
    let newer = script(
        "newer",
        &format!(
            "echo {}",
            q(&format!("{MARKER}{{\"proto\":99,\"sessions\":7}}"))
        ),
    );
    let silent = script("silent", "echo 'just talking'");
    let cases: Vec<(String, Expect)> = vec![
        (
            "/nonexistent/agent-swarm".into(),
            |e| matches!(e, SshError::RemoteMissing { bin, .. } if bin == "/nonexistent/agent-swarm"),
        ),
        (old, |e| matches!(e, SshError::RemoteTooOld { .. })),
        (newer, |e| {
            matches!(e, SshError::OtherProto { proto: 99, .. })
                && e.to_string().contains("snapshot format 99")
        }),
        (
            silent,
            |e| matches!(e, SshError::Protocol { detail, .. } if detail.contains("just talking")),
        ),
    ];
    let probe = nugget("x");
    ssh.connect(&probe, false).unwrap();
    for (bin, ok) in cases {
        let e = api::fetch(&ssh, &nugget(&bin), &GroupSelection::All).unwrap_err();
        assert!(ok(&e), "{bin}: {e:?}");
    }
    // a remote whose own config is broken answers with the error in it
    std::fs::write(remote.root.path().join("config/config.toml"), "[tmux\n").unwrap();
    let s = api::fetch(&ssh, &nugget("~/bin/agent-swarm"), &GroupSelection::All).unwrap();
    assert!(s.error.unwrap().contains("config error"));
}

#[test]
fn connections_refused_stale_and_concurrent() {
    let remote = remote_env();
    let fake = FakeSsh::new(&remote);
    let rt = ShortDir::new();
    let ssh = Ssh::new(&fake.ssh_config(20_000), rt.path());
    let host = nugget("~/bin/agent-swarm");

    // a login that fails is classified, and leaves nothing behind
    fake.set("refuse", true);
    let e = ssh.connect(&host, false).unwrap_err();
    assert!(matches!(e, SshError::AuthFailed { .. }), "{e:?}");
    fake.set("refuse", false);
    let leftovers: Vec<String> = std::fs::read_dir(ssh.socket_dir())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(leftovers, ["nugget.lock"], "only the lock file stays");

    // a stale socket: not connected, the guard refuses, connect replaces it
    let cp = ssh.control_path(&host).unwrap();
    std::fs::write(&cp, "stale").unwrap();
    assert_eq!(ssh.check(&host).unwrap(), Check::Stale);
    assert!(!ssh.connected(&host));
    assert!(matches!(
        api::fetch(&ssh, &host, &GroupSelection::All),
        Err(SshError::NotConnected(_))
    ));
    assert_eq!(ssh.connect(&host, false).unwrap(), Connected::Opened);
    assert_eq!(std::fs::read_to_string(&cp).unwrap().trim(), "open");

    // background calls at the same time share the connection
    let threads: Vec<_> = (0..6)
        .map(|i| {
            let (ssh, host) = (ssh.clone(), host.clone());
            std::thread::spawn(move || {
                let g = if i % 2 == 0 { "herald" } else { "other" };
                api::fetch(&ssh, &host, &sel(&[g])).map(|s| (g, titles(&s)))
            })
        })
        .collect();
    for t in threads {
        let (g, t) = t.join().unwrap().unwrap();
        let want: &[&str] = if g == "herald" {
            &["getaway", "shell"]
        } else {
            &["else"]
        };
        assert_eq!(t, want);
    }

    // connects at the same time: exactly one opens it
    ssh.disconnect(&host).unwrap();
    let before = fake
        .calls()
        .iter()
        .filter(|c| c.contains("ControlMaster=yes"))
        .count();
    let threads: Vec<_> = (0..4)
        .map(|_| {
            let (ssh, host) = (ssh.clone(), host.clone());
            std::thread::spawn(move || ssh.connect(&host, false))
        })
        .collect();
    let results: Vec<Connected> = threads
        .into_iter()
        .map(|t| t.join().unwrap().unwrap())
        .collect();
    assert_eq!(
        results.iter().filter(|r| **r == Connected::Opened).count(),
        1,
        "{results:?}"
    );
    let opens = fake
        .calls()
        .iter()
        .filter(|c| c.contains("ControlMaster=yes"))
        .count();
    assert_eq!(opens - before, 1, "one opener ran");
    ssh.disconnect(&host).unwrap();
}

/// "Disconnected" means closed: `disconnect` returns when the socket is
/// gone, not when ssh has answered the exit request.
#[test]
fn disconnect_returns_when_the_connection_is_gone() {
    let remote = Env::new();
    let fake = FakeSsh::new(&remote);
    let rt = ShortDir::new();
    let ssh = Ssh::new(&fake.ssh_config(10_000), rt.path());
    let host = nugget("~/bin/agent-swarm");
    let cp = ssh.control_path(&host).unwrap();

    // the connection goes 400 ms after the answer
    ssh.connect(&host, false).unwrap();
    fake.set("slow-exit", true);
    assert!(ssh.disconnect(&host).unwrap());
    assert!(
        !cp.exists(),
        "disconnect returned before the socket was gone"
    );
    assert_eq!(ssh.connect(&host, false).unwrap(), Connected::Opened);
    fake.set("slow-exit", false);

    // the answer leaves a socket nothing listens on: removed like a stale one
    fake.set("exit-leaves-stale", true);
    let start = Instant::now();
    assert!(ssh.disconnect(&host).unwrap());
    assert!(!cp.exists());
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "{:?}",
        start.elapsed()
    );
    fake.set("exit-leaves-stale", false);
    assert_eq!(ssh.connect(&host, false).unwrap(), Connected::Opened);
    assert!(ssh.disconnect(&host).unwrap());
}

/// A disconnect waits only for the socket file it closed: when another
/// connect (it holds the machine's lock, a disconnect does not) opens a
/// new connection at the same path right after the old one went, the
/// disconnect has done its work and says so at once, and the new
/// connection is left alone. The same file still there is still an error.
#[test]
fn a_new_connection_at_the_same_path_is_not_the_one_disconnect_closed() {
    let remote = Env::new();
    let fake = FakeSsh::new(&remote);
    let rt = ShortDir::new();
    let ssh = Ssh::new(&fake.ssh_config(10_000), rt.path());
    let host = nugget("~/bin/agent-swarm");
    let cp = ssh.control_path(&host).unwrap();

    ssh.connect(&host, false).unwrap();
    fake.set("exit-reopens", true);
    let start = Instant::now();
    let r = ssh.disconnect(&host);
    let took = start.elapsed();
    fake.set("exit-reopens", false);
    assert!(matches!(r, Ok(true)), "{r:?}");
    assert!(
        took < Duration::from_secs(2),
        "waited on the new file: {took:?}"
    );
    assert_eq!(std::fs::read_to_string(&cp).unwrap(), "reopened\n");
    assert_eq!(ssh.check(&host).unwrap(), Check::Open);

    // the exit fails and the same file stays: the error, at once
    fake.set("exit-fails", true);
    let e = ssh.disconnect(&host).unwrap_err();
    assert!(
        matches!(&e, SshError::Failed { stderr, .. } if stderr.contains("exit request failed")),
        "{e:?}"
    );
    fake.set("exit-fails", false);
    assert!(ssh.disconnect(&host).unwrap());
    assert!(!cp.exists());
}

/// A connection that the check saw open and that ended by itself before
/// `disconnect` looked at its socket file is closed: no `-O exit` is sent
/// (it could only reach a newcomer's socket at that path).
#[test]
fn a_connection_gone_by_itself_after_the_check_is_closed_without_an_exit() {
    let remote = Env::new();
    let fake = FakeSsh::new(&remote);
    let rt = ShortDir::new();
    let ssh = Ssh::new(&fake.ssh_config(10_000), rt.path());
    let host = nugget("~/bin/agent-swarm");
    let cp = ssh.control_path(&host).unwrap();

    ssh.connect(&host, false).unwrap();
    fake.set("check-then-gone", true);
    let before = fake.calls().len();
    let r = ssh.disconnect(&host);
    let calls = fake.calls()[before..].to_vec();
    assert!(matches!(r, Ok(true)), "{r:?}");
    assert!(!cp.exists());
    assert!(
        calls.iter().any(|c| c.contains("-O check")),
        "the check ran: {calls:?}"
    );
    assert!(
        !calls.iter().any(|c| c.contains("-O exit")),
        "an exit was sent: {calls:?}"
    );
    assert!(!fake.dir.path().join("check-then-gone").exists());
    // and the next connect opens a new one as usual
    assert_eq!(ssh.connect(&host, false).unwrap(), Connected::Opened);
    assert!(ssh.disconnect(&host).unwrap());
}

/// The fake, like ssh, takes the first value of a repeated `-o` option, so
/// a `ControlPath` in `[ssh] args` cannot move our own.
#[test]
fn the_first_value_of_an_option_wins() {
    let remote = remote_env();
    let fake = FakeSsh::new(&remote);
    let rt = ShortDir::new();
    let ssh = Ssh::new(&fake.ssh_config(10_000), rt.path());
    let host = nugget("~/bin/agent-swarm");
    ssh.connect(&host, false).unwrap();
    let mut cfg = fake.ssh_config(10_000);
    let elsewhere = rt.path().join("elsewhere.sock");
    cfg.args.extend([
        "-o".to_string(),
        format!("ControlPath={}", elsewhere.display()),
        "-o".to_string(),
        "ControlMaster=yes".to_string(),
    ]);
    let other = Ssh::new(&cfg, rt.path());
    assert!(other.connected(&host));
    let s = api::fetch(&other, &host, &sel(&["herald"])).unwrap();
    assert_eq!(titles(&s), ["getaway", "shell"]);
    assert!(!elsewhere.exists());
    assert!(ssh.disconnect(&host).unwrap());
}

/// The fake, like ssh, puts the remote command's stderr on its stdout only
/// when a terminal was asked for there (`-tt`, as the attach does), not by
/// what its own stdin is: over pipes `-tt` merges, `-T` keeps them apart.
#[test]
fn the_fake_merges_stderr_into_stdout_only_with_a_terminal_there() {
    let remote = Env::new();
    let fake = FakeSsh::new(&remote);
    let rt = ShortDir::new();
    let ssh = Ssh::new(&fake.ssh_config(10_000), rt.path());
    let host = nugget("~/bin/agent-swarm");
    ssh.connect(&host, false).unwrap();
    let line = "echo out; echo err >&2";
    // `-tt`
    let out = ssh
        .attach_command(&host, line)
        .unwrap()
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    let (so, se) = (
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert!(out.status.success(), "{out:?}");
    assert!(so.contains("out") && so.contains("err"), "{so:?} / {se:?}");
    assert!(!se.contains("err"), "{so:?} / {se:?}");
    // `-T`
    let o = ssh.run_line(&host, line, None, None).unwrap();
    assert_eq!(o.stdout, "out\n", "{o:?}");
    assert!(o.stderr.contains("err"), "{o:?}");
    assert!(ssh.disconnect(&host).unwrap());
}

/// R15: an opener that finds the control socket taken (by an opener
/// outside agent-swarm's lock) says "disabling multiplexing" and stays in
/// the foreground, like ssh without `-f`: it is stopped, and the open
/// connection is used; when that one is gone again, it is an error.
#[test]
fn an_opener_that_finds_the_socket_taken_is_stopped() {
    let remote = Env::new();
    let fake = FakeSsh::new(&remote);
    let rt = ShortDir::new();
    let ssh = Ssh::new(&fake.ssh_config(10_000), rt.path());
    let host = nugget("~/bin/agent-swarm");
    let fakes = || ssh_fixture::processes_with(&fake.binary.to_string_lossy());

    fake.set("race-open", true);
    let start = Instant::now();
    assert_eq!(ssh.connect(&host, false).unwrap(), Connected::AlreadyOpen);
    assert!(
        start.elapsed() < Duration::from_secs(4),
        "{:?}",
        start.elapsed()
    );
    assert!(ssh.connected(&host));
    common::wait_until("the stopped opener to go", Duration::from_secs(5), || {
        fakes().is_empty()
    });
    assert!(ssh.disconnect(&host).unwrap());

    fake.set("race-gone", true);
    let e = ssh.connect(&host, false).unwrap_err();
    assert!(
        matches!(&e, SshError::Failed { stderr, .. } if stderr.contains("gone again")),
        "{e:?}"
    );
    assert!(!ssh.connected(&host));
    common::wait_until("the stopped opener to go", Duration::from_secs(5), || {
        fakes().is_empty()
    });
    // and then it opens as usual
    assert_eq!(ssh.connect(&host, false).unwrap(), Connected::Opened);
    assert!(ssh.disconnect(&host).unwrap());
}

/// A `ControlMaster yes` (or `ask`) in `[ssh] args` (or the user's ssh
/// config) would make every `-O check` and `-O exit` log in by itself,
/// past the control socket, as the fake does like ssh: the guard before
/// the user's arguments keeps them on the socket.
#[test]
fn a_control_master_in_the_users_arguments_never_makes_a_control_command_log_in() {
    let remote = Env::new();
    let fake = FakeSsh::new(&remote);
    let host = nugget("~/bin/agent-swarm");
    for master in ["yes", "ask"] {
        let rt = ShortDir::new();
        let mut cfg = fake.ssh_config(10_000);
        cfg.args
            .extend(["-o".to_string(), format!("ControlMaster={master}")]);
        let ssh = Ssh::new(&cfg, rt.path());
        assert_eq!(ssh.check(&host).unwrap(), Check::Closed);
        assert_eq!(ssh.connect(&host, false).unwrap(), Connected::Opened);
        assert_eq!(ssh.check(&host).unwrap(), Check::Open);
        assert!(ssh.master_pid(&host).is_some());
        let out = ssh.run(&host, &["version".into()], None, None).unwrap();
        assert!(out.success(), "{out:?}");
        assert!(ssh.disconnect(&host).unwrap());
        assert!(!ssh.control_path(&host).unwrap().exists());
        assert_eq!(ssh.check(&host).unwrap(), Check::Closed);
        assert!(fake.logins().is_empty(), "{master}: {:?}", fake.logins());
    }
    // the fake is as strict as ssh: a control command whose first
    // ControlMaster is `yes` logs in (and its guard-less login is refused)
    let o = std::process::Command::new(&fake.binary)
        .args(["-o", "ControlMaster=yes", "-o", "ControlMaster=no"])
        .args(["-O", "check", "--", "nugget"])
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(255));
    assert!(
        String::from_utf8_lossy(&o.stderr).contains("Connection closed by UNKNOWN port 65535"),
        "{o:?}"
    );
    assert_eq!(fake.logins(), ["-O check nugget"]);
}

/// Every log record of this test program whose text names `slowpoke`
/// (other tests run alongside): its level and text. Only
/// [`a_call_that_fails_by_itself_is_logged_below_warn`] installs it (a
/// process has one logger).
static RECORDS: std::sync::Mutex<Vec<(log::Level, String)>> = std::sync::Mutex::new(Vec::new());

struct Capture;

impl log::Log for Capture {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log::Record<'_>) {
        let text = record.args().to_string();
        if text.contains("slowpoke") {
            RECORDS.lock().unwrap().push((record.level(), text));
        }
    }

    fn flush(&self) {}
}

static CAPTURE: Capture = Capture;

/// A call that times out, or whose output passes the limit, is reported
/// to its caller as an error (and the callers log it as they see fit: the
/// machine watchers once per change). The SSH layer's own line about it is
/// at debug level: at warn it would repeat on every poll of a machine that
/// does not answer.
#[test]
fn a_call_that_fails_by_itself_is_logged_below_warn() {
    log::set_logger(&CAPTURE).unwrap();
    log::set_max_level(log::LevelFilter::Trace);
    let remote = Env::new();
    let fake = FakeSsh::new(&remote);
    let rt = ShortDir::new();
    let ssh = Ssh::new(&fake.ssh_config(10_000), rt.path());
    let host = Remote {
        name: "slowpoke".into(),
        dest: "slowpoke".into(),
        bin: "~/bin/agent-swarm".into(),
    };
    ssh.connect(&host, false).unwrap();
    fake.set("hang-run", true);
    for _ in 0..3 {
        let e = ssh
            .run_line(&host, "true", None, Some(Duration::from_millis(200)))
            .unwrap_err();
        assert!(matches!(e, SshError::Timeout { op: "run", .. }), "{e:?}");
    }
    fake.set("hang-run", false);
    let e = ssh
        .run_line(&host, "head -c 40000000 /dev/zero", None, None)
        .unwrap_err();
    assert!(
        matches!(&e, SshError::Protocol { detail, .. } if detail.contains("MiB")),
        "{e:?}"
    );
    assert!(ssh.disconnect(&host).unwrap());
    let records = RECORDS.lock().unwrap().clone();
    let loud: Vec<_> = records
        .iter()
        .filter(|(l, _)| *l <= log::Level::Warn)
        .collect();
    assert!(loud.is_empty(), "{loud:#?}");
    // (still said, at debug level)
    let said = |what: &str| {
        records
            .iter()
            .filter(|(l, m)| *l == log::Level::Debug && m.contains(what))
            .count()
    };
    assert_eq!(said("timed out after 200 ms"), 3, "{records:#?}");
    assert_eq!(said("MiB on stdout"), 1, "{records:#?}");
}

/// One `Ssh` used from several threads at once for one machine: connects,
/// checks, calls and disconnects together. The locks hold (never two
/// openers at a time, and every opener belongs to one connect that opened
/// or failed), every result is one that the race explains, and afterwards
/// one disconnect closes it and nothing is left running.
#[test]
fn one_client_used_from_several_threads_for_one_machine() {
    use std::sync::{Arc, Barrier};
    let remote = Env::new();
    let fake = FakeSsh::new(&remote);
    let rt = ShortDir::new();
    let ssh = Ssh::new(&fake.ssh_config(10_000), rt.path());
    let host = nugget("~/bin/agent-swarm");
    // a login takes 0.2 s: the others meet it at every stage
    fake.slow_connect(2);
    let barrier = Arc::new(Barrier::new(8));
    #[derive(Debug)]
    enum Done {
        Connect(Result<Connected, SshError>),
        Check(Result<Check, SshError>),
        Run(Result<String, SshError>),
        Disconnect(Result<bool, SshError>),
    }
    let threads: Vec<_> = (0..8u64)
        .map(|i| {
            let (ssh, host, barrier) = (ssh.clone(), host.clone(), Arc::clone(&barrier));
            std::thread::spawn(move || {
                // rounds that all start together; within one, each call
                // starts at its own offset, so that the calls meet the
                // others (and the 0.2 s login) at every stage
                (0..8u64)
                    .map(|round| {
                        barrier.wait();
                        let offset = (i * 37 + round * 53) % 5 * 60;
                        std::thread::sleep(Duration::from_millis(offset));
                        match i % 4 {
                            0 => Done::Connect(ssh.connect(&host, false)),
                            1 => Done::Check(ssh.check(&host)),
                            2 => Done::Run(
                                ssh.run_line(&host, "echo hi", None, None).map(|o| o.stdout),
                            ),
                            _ => Done::Disconnect(ssh.disconnect(&host)),
                        }
                    })
                    .collect::<Vec<_>>()
            })
        })
        .collect();
    let results: Vec<Done> = threads
        .into_iter()
        .flat_map(|t| t.join().unwrap())
        .collect();
    let (mut opened, mut failed) = (0, 0);
    for r in &results {
        let ok = match r {
            Done::Connect(Ok(Connected::Opened)) => {
                opened += 1;
                true
            }
            Done::Connect(Ok(Connected::AlreadyOpen)) => true,
            // a disconnect closed it right after the opener had opened it
            Done::Connect(Err(SshError::Failed { stderr, .. }))
                if stderr.contains("without leaving a shared connection") =>
            {
                failed += 1;
                true
            }
            Done::Check(Ok(Check::Open | Check::Closed)) => true,
            Done::Run(Ok(out)) => out == "hi\n",
            Done::Run(Err(SshError::NotConnected(n))) => n == "nugget",
            // the guard ended it: a disconnect closed the connection during
            // the call, and a connect had opened a new one by the time the
            // call looked again. That cannot be told from an open
            // connection that refused the session without saying so: the
            // guard's line as it is.
            Done::Run(Err(SshError::Failed { host, code, stderr })) => {
                host == "nugget"
                    && *code == Some(255)
                    && stderr.trim_end() == "Connection closed by UNKNOWN port 65535"
            }
            // A disconnect waits only for the socket file it holds (a new
            // one at the path is another connect's; one already gone is
            // closed without an exit) and gives no error here: the fake's
            // `-O exit` fails only when the socket is gone or stale, and
            // nothing here leaves a stale one; every socket file is in a
            // directory that stays open, so looking at it never fails.
            Done::Disconnect(Ok(_)) => true,
            _ => false,
        };
        assert!(ok, "unexpected: {r:?}\nall: {results:#?}");
    }
    assert!(opened >= 2, "{results:#?}");
    let kinds = |f: fn(&Done) -> bool| results.iter().filter(|r| f(r)).count();
    assert!(
        kinds(|r| matches!(r, Done::Run(Ok(_)))) >= 1,
        "{results:#?}"
    );
    assert!(
        kinds(|r| matches!(r, Done::Check(Ok(Check::Open)))) >= 1,
        "{results:#?}"
    );
    assert!(
        kinds(|r| matches!(r, Done::Disconnect(Ok(true)))) >= 1,
        "{results:#?}"
    );
    // one login at a time, one per connect that ran an opener
    let connects = fake.connects();
    for pair in connects.chunks(2) {
        assert_eq!(pair, ["begin nugget", "end nugget"], "{connects:?}");
    }
    assert_eq!(connects.len() / 2, opened + failed, "{connects:?}");
    assert!(fake.logins().is_empty(), "{:?}", fake.logins());
    // and then it is in one piece
    ssh.disconnect(&host).unwrap();
    assert_eq!(ssh.check(&host).unwrap(), Check::Closed);
    assert_eq!(ssh.connect(&host, false).unwrap(), Connected::Opened);
    assert!(ssh.disconnect(&host).unwrap());
    let fakes = || ssh_fixture::processes_with(&fake.binary.to_string_lossy());
    common::wait_until("every fake ssh to end", Duration::from_secs(5), || {
        fakes().is_empty()
    });
}
