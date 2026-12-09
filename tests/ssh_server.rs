//! The SSH layer against a real, private OpenSSH server
//! (`tests/common/ssh.rs`; `sshd -i` through the client's `ProxyCommand`,
//! no TCP): connection sharing, idle expiry, stale sockets, the guard,
//! concurrent connects, real error texts and terminals. Every test skips
//! itself when the server cannot run here. No real machine and no `~/.ssh`
//! is used: the client config comes with `-F`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;
#[path = "common/ssh.rs"]
mod ssh_fixture;

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use agent_swarm::core::api::{self, GroupSelection};
use agent_swarm::core::ssh::{Check, Connected, Remote, Ssh, SshError};
use common::{Env, wait_until};
use ssh_fixture::{Proc, ShortDir, SshServer, processes_with, remote_wrapper};

/// A server, a remote installation reached through it, and a client.
struct Rig {
    server: SshServer,
    remote: Env,
    _rt: ShortDir,
    ssh: Ssh,
    host: Remote,
}

fn rig(idle_exit_s: u64) -> Option<Rig> {
    let server = SshServer::start()?;
    let remote = Env::new();
    let bin = remote.root.path().join("home/bin/agent-swarm");
    remote_wrapper(&remote, &bin);
    let rt = ShortDir::new();
    let ssh = Ssh::new(&server.ssh_config(idle_exit_s), rt.path());
    let host = Remote {
        name: "probe".into(),
        dest: "probe".into(),
        bin: bin.to_string_lossy().into_owned(),
    };
    Some(Rig {
        server,
        remote,
        _rt: rt,
        ssh,
        host,
    })
}

fn alive(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

#[test]
fn connect_check_use_and_disconnect() {
    let Some(r) = rig(60) else { return };
    let w = r.remote.work.to_string_lossy().into_owned();
    r.remote.run(&["add", &w, "-t", "getaway", "-g", "herald"]);
    assert_eq!(r.ssh.check(&r.host).unwrap(), Check::Closed);
    assert!(!r.ssh.connected(&r.host));

    let t = Instant::now();
    assert_eq!(r.ssh.connect(&r.host, false).unwrap(), Connected::Opened);
    assert!(t.elapsed() < Duration::from_secs(10));
    assert_eq!(r.server.logins(), 1);
    assert!(r.ssh.connected(&r.host));
    let pid = r.ssh.master_pid(&r.host).expect("master pid");
    assert!(alive(pid));
    // nothing of the opener is left in the socket dir but the socket (and
    // the lock file, which is never removed)
    let mut files: Vec<String> = std::fs::read_dir(r.ssh.socket_dir())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    files.sort();
    assert_eq!(files, ["probe.lock", "probe.sock"]);

    // everything after that reuses it: no second login
    let s = api::fetch(&r.ssh, &r.host, &GroupSelection::All).unwrap();
    assert_eq!(s.sessions.len(), 1);
    assert_eq!(s.sessions[0].title, "getaway");
    let out = r
        .ssh
        .run(&r.host, &strings(&["version"]), None, None)
        .unwrap();
    assert_eq!(
        out.stdout.trim(),
        format!("agent-swarm {}", env!("CARGO_PKG_VERSION"))
    );
    let out = r
        .ssh
        .run_line(
            &r.host,
            "read x; echo \"got $x\"; echo e >&2; exit 7",
            Some(b"in\n"),
            None,
        )
        .unwrap();
    assert_eq!(
        (out.stdout.as_str(), out.stderr.as_str(), out.code),
        ("got in\n", "e", Some(7))
    );
    let out = r
        .ssh
        .run_line(&r.host, "no-such-program-here", None, None)
        .unwrap();
    assert_eq!(out.code, Some(127));
    assert_eq!(
        r.ssh.connect(&r.host, false).unwrap(),
        Connected::AlreadyOpen
    );
    assert_eq!(r.server.logins(), 1);

    assert!(r.ssh.disconnect(&r.host).unwrap());
    assert!(!r.ssh.control_path(&r.host).unwrap().exists());
    wait_until("the connection to end", Duration::from_secs(5), || {
        !alive(pid)
    });
    assert!(!r.ssh.connected(&r.host));
    assert!(!r.ssh.disconnect(&r.host).unwrap());
}

#[test]
fn an_unused_connection_closes_by_itself_and_checks_keep_it_open() {
    let Some(r) = rig(3) else { return };
    r.ssh.connect(&r.host, false).unwrap();
    let cp = r.ssh.control_path(&r.host).unwrap();
    // a check every 500 ms counts as use: still open after twice the idle time
    let start = Instant::now();
    let mut last_use = Instant::now();
    while start.elapsed() < Duration::from_secs(6) {
        assert!(
            r.ssh.connected(&r.host),
            "closed after {:?}",
            start.elapsed()
        );
        last_use = Instant::now();
        std::thread::sleep(Duration::from_millis(500));
    }
    // no use: gone (socket removed) soon after idle_exit_s; watched on disk,
    // because a check would count as use. OpenSSH counts whole seconds, so
    // "3 s" is more than 2.
    wait_until(
        "the idle connection to close",
        Duration::from_secs(10),
        || !cp.exists(),
    );
    assert!(
        last_use.elapsed() >= Duration::from_secs(2),
        "{:?}",
        last_use.elapsed()
    );
    assert_eq!(r.ssh.check(&r.host).unwrap(), Check::Closed);
}

#[test]
fn a_killed_connection_leaves_a_stale_socket_that_connect_replaces() {
    let Some(r) = rig(60) else { return };
    r.ssh.connect(&r.host, false).unwrap();
    let pid = r.ssh.master_pid(&r.host).unwrap();
    let ok = Command::new("kill")
        .args(["-KILL", &pid.to_string()])
        .status()
        .unwrap()
        .success();
    assert!(ok);
    wait_until(
        "the killed connection to end",
        Duration::from_secs(5),
        || !alive(pid),
    );
    let cp = r.ssh.control_path(&r.host).unwrap();
    assert!(cp.exists(), "a killed connection leaves its socket");
    assert_eq!(r.ssh.check(&r.host).unwrap(), Check::Stale);
    assert!(!r.ssh.connected(&r.host));
    // the guard: no login from a background call
    let before = r.server.logins();
    let e = r
        .ssh
        .run(&r.host, &strings(&["version"]), None, None)
        .unwrap_err();
    assert!(matches!(e, SshError::NotConnected(_)), "{e:?}");
    assert_eq!(r.server.logins(), before);

    assert_eq!(r.ssh.connect(&r.host, false).unwrap(), Connected::Opened);
    assert_eq!(r.server.logins(), before + 1);
    assert!(r.ssh.connected(&r.host));
    r.ssh.disconnect(&r.host).unwrap();
}

#[test]
fn background_calls_never_log_in() {
    use std::io::IsTerminal;
    let Some(r) = rig(60) else { return };
    // no socket: refused at once, ssh not even started
    let t = Instant::now();
    let e = r
        .ssh
        .run(&r.host, &strings(&["list"]), None, None)
        .unwrap_err();
    assert!(matches!(e, SshError::NotConnected(_)), "{e:?}");
    // a file in the socket's place (not a listening socket): ssh runs,
    // finds no connection, and the guard stops the login
    let cp = r.ssh.control_path(&r.host).unwrap();
    agent_swarm::core::ssh::ensure_private_dir(&r.ssh.socket_dir()).unwrap();
    std::fs::write(&cp, "").unwrap();
    let log_before = r.server.log();
    let e = r
        .ssh
        .run(&r.host, &strings(&["list"]), None, None)
        .unwrap_err();
    assert!(matches!(e, SshError::NotConnected(_)), "{e:?}");
    assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(r.server.log(), log_before, "the server saw nothing");
    assert_eq!(r.server.logins(), 0);
    std::fs::remove_file(&cp).unwrap();
    // in the foreground without a terminal: the same
    if !(std::io::stdin().is_terminal() && std::io::stderr().is_terminal()) {
        assert!(matches!(
            r.ssh.foreground_command(&r.host, "true", false),
            Err(SshError::NotConnected(_))
        ));
    }
}

#[test]
fn two_connects_at_once_open_one_connection() {
    let Some(r) = rig(60) else { return };
    let threads: Vec<_> = (0..3)
        .map(|_| {
            let (ssh, host) = (r.ssh.clone(), r.host.clone());
            std::thread::spawn(move || ssh.connect(&host, false))
        })
        .collect();
    let results: Vec<Connected> = threads
        .into_iter()
        .map(|t| t.join().unwrap().unwrap())
        .collect();
    assert_eq!(
        results.iter().filter(|c| **c == Connected::Opened).count(),
        1,
        "{results:?}"
    );
    assert_eq!(r.server.logins(), 1);
    let cp = r.ssh.control_path(&r.host).unwrap();
    let masters = processes_with(&format!("ControlPath={}", cp.display()));
    assert_eq!(masters.len(), 1, "{masters:?}");
    assert!(r.ssh.connected(&r.host));
    r.ssh.disconnect(&r.host).unwrap();
}

/// A connect to `alias` fails as `want` says and leaves nothing behind.
fn failing_connect(alias: &str, want: fn(&SshError) -> bool) {
    failing_connect_with(alias, |_| {}, want);
}

/// [`failing_connect`], with `setup` run on the server first.
fn failing_connect_with(alias: &str, setup: fn(&SshServer), want: fn(&SshError) -> bool) {
    let Some(r) = rig(60) else { return };
    setup(&r.server);
    let host = Remote {
        name: alias.into(),
        dest: alias.into(),
        bin: r.host.bin.clone(),
    };
    let e = r.ssh.connect(&host, false).unwrap_err();
    assert!(want(&e), "{alias}: {e:?}");
    let cp = r.ssh.control_path(&host).unwrap();
    assert!(!cp.exists());
    assert!(processes_with(&cp.to_string_lossy()).is_empty());
    let files: Vec<String> = std::fs::read_dir(r.ssh.socket_dir())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(files, [format!("{alias}.lock")]);
}

#[test]
fn a_refused_key_is_a_login_failure() {
    failing_connect("badkey", |e| {
        matches!(e, SshError::AuthFailed { host, .. } if host == "badkey")
            && e.to_string().contains("run `ssh badkey`")
    });
}

/// The one test that uses TCP: ssh connects to a loopback port nothing
/// listens on (one this test bound and released a moment ago). The texts
/// are classified without a network in `src/core/ssh/tests.rs`.
#[test]
#[ignore = "opens a TCP connection to a closed loopback port; run by hand"]
fn a_closed_port_is_unreachable() {
    failing_connect_with(
        "closed",
        |server| server.add_closed_alias(ssh_fixture::free_port()),
        |e| matches!(e, SshError::Unreachable { detail, .. } if detail.contains("Connection refused")),
    );
}

#[test]
fn an_unknown_host_key_says_how_to_accept_it() {
    failing_connect("unknownkey", |e| {
        matches!(e, SshError::HostKey { .. }) && e.to_string().contains("once to accept")
    });
}

#[test]
fn a_terminal_is_given_with_tty() {
    let Some(r) = rig(60) else { return };
    r.ssh.connect(&r.host, false).unwrap();
    let status = |tty: bool| {
        let mut c = r
            .ssh
            .foreground_command(&r.host, "test -t 0 && test -t 1 && exit 42; exit 1", tty)
            .unwrap();
        c.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .code()
    };
    assert_eq!(status(true), Some(42));
    assert_eq!(status(false), Some(1));
    assert_eq!(r.server.logins(), 1);
    r.ssh.disconnect(&r.host).unwrap();
}

/// Kill a shared connection hard (it leaves its socket file: stale).
fn kill_master(r: &Rig, host: &Remote) {
    let pid = r.ssh.master_pid(host).expect("master pid");
    let ok = Command::new("kill")
        .args(["-KILL", &pid.to_string()])
        .status()
        .unwrap()
        .success();
    assert!(ok);
    wait_until(
        "the killed connection to end",
        Duration::from_secs(5),
        || !alive(pid),
    );
    assert!(r.ssh.control_path(host).unwrap().exists());
}

/// `LogLevel QUIET` in the user's ssh config hides the texts that tell a
/// stale socket and a stopped guard apart; ours (`LogLevel=INFO` first on
/// the command line) wins over it.
#[test]
fn a_quiet_log_level_in_the_users_config_changes_nothing() {
    let Some(r) = rig(60) else { return };
    let host = Remote {
        name: "quiet".into(),
        dest: "quiet".into(),
        bin: r.host.bin.clone(),
    };
    assert_eq!(r.ssh.connect(&host, false).unwrap(), Connected::Opened);
    assert!(r.ssh.connected(&host));
    kill_master(&r, &host);
    assert_eq!(r.ssh.check(&host).unwrap(), Check::Stale);
    let before = r.server.logins();
    let e = r
        .ssh
        .run(&host, &strings(&["version"]), None, None)
        .unwrap_err();
    assert!(matches!(e, SshError::NotConnected(_)), "{e:?}");
    assert_eq!(r.server.logins(), before);
    // the stale socket is replaced
    assert_eq!(r.ssh.connect(&host, false).unwrap(), Connected::Opened);
    let out = r
        .ssh
        .run(&host, &strings(&["version"]), None, None)
        .unwrap();
    assert!(out.stdout.starts_with("agent-swarm "), "{out:?}");
    assert!(r.ssh.disconnect(&host).unwrap());
    // a plain file in the socket's place: the guard stops the client
    let cp = r.ssh.control_path(&host).unwrap();
    std::fs::write(&cp, "").unwrap();
    let e = r
        .ssh
        .run(&host, &strings(&["version"]), None, None)
        .unwrap_err();
    assert!(matches!(e, SshError::NotConnected(_)), "{e:?}");
    std::fs::remove_file(&cp).unwrap();
}

/// A `RemoteCommand` in the user's ssh config for the host would clash
/// with every command line ("Cannot execute command-line and remote
/// command"); `RemoteCommand=none` comes first.
#[test]
fn a_remote_command_in_the_users_config_changes_nothing() {
    let Some(r) = rig(60) else { return };
    let host = Remote {
        name: "remotecmd".into(),
        dest: "remotecmd".into(),
        bin: r.host.bin.clone(),
    };
    assert_eq!(r.ssh.connect(&host, false).unwrap(), Connected::Opened);
    let out = r
        .ssh
        .run(&host, &strings(&["version"]), None, None)
        .unwrap();
    assert_eq!(
        (out.stdout.trim(), out.code),
        (
            format!("agent-swarm {}", env!("CARGO_PKG_VERSION")).as_str(),
            Some(0)
        ),
        "{out:?}"
    );
    assert!(r.ssh.disconnect(&host).unwrap());
}

/// Not a test of its own: run by
/// `the_private_sshd_ends_when_the_test_process_is_killed` in a child
/// process (it does nothing without the variable): opens a shared
/// connection and prints the pids of both of its ends and the directories
/// to remove.
#[test]
fn sshd_hard_kill_helper() {
    use std::io::Write;
    if std::env::var_os("AGENT_SWARM_TEST_SSHD_HELPER").is_none() {
        return;
    }
    let Some(server) = SshServer::start() else {
        println!("NO-SERVER");
        return;
    };
    let rt = ShortDir::new();
    let ssh = Ssh::new(&server.ssh_config(60), rt.path());
    let host = Remote {
        name: "probe".into(),
        dest: "probe".into(),
        bin: "agent-swarm".into(),
    };
    ssh.connect(&host, false).unwrap();
    let master = ssh.master_pid(&host).unwrap();
    let servers: Vec<String> = server.servers().iter().map(|p| p.pid.to_string()).collect();
    println!(
        "SSHD {master} {} {} {}",
        servers.join(","),
        server.dir.path().display(),
        rt.path().display()
    );
    std::io::stdout().flush().unwrap();
    std::thread::sleep(Duration::from_secs(60));
}

/// After a test process is killed with SIGKILL (its `Drop` never runs),
/// a watcher ends the server side of each connection when the test
/// process is gone, and the shared connection then ends too. A command
/// still running there without a terminal is not signalled: it ends by
/// itself, or when it next writes (broken pipe).
///
/// The test skips only when the helper says `NO-SERVER` (no sshd here
/// and `AGENT_SWARM_TEST_REQUIRE_SSHD` not set; with it set the helper
/// panics instead). A helper that ends without printing its pids, also
/// one that fails after starting the server, fails the test with its
/// output; its stderr (a panic message) is passed through.
#[test]
fn the_private_sshd_ends_when_the_test_process_is_killed() {
    use std::io::BufRead;
    /// The helper, ended and collected however the test ends.
    struct Helper(std::process::Child);
    impl Drop for Helper {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut helper = Helper(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "sshd_hard_kill_helper",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("AGENT_SWARM_TEST_SSHD_HELPER", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let stdout = helper.0.stdout.take().unwrap();
    let mut found = None;
    let mut no_server = false;
    let mut output = Vec::new();
    for line in std::io::BufReader::new(stdout).lines() {
        let line = match line {
            Ok(line) => line,
            Err(e) => {
                output.push(format!("(reading its output failed: {e})"));
                break;
            }
        };
        if line.contains("NO-SERVER") {
            no_server = true;
            break;
        }
        // (libtest's "test ... " may come first on the same line)
        if let Some(i) = line.find("SSHD ") {
            let w: Vec<String> = line[i + 5..]
                .split_whitespace()
                .map(str::to_string)
                .collect();
            found = Some(w);
            break;
        }
        // libtest's summary is its last line: stop there
        let end = line.contains("test result:");
        output.push(line);
        if end {
            break;
        }
    }
    let Some(w) = found else {
        drop(helper);
        if no_server {
            eprintln!("skipping: private SSH server unavailable");
            return;
        }
        panic!(
            "the helper ended without printing its pids: it failed to start the private \
             SSH server, or failed after it started; its output:\n{}",
            output.join("\n")
        );
    };
    let [master, servers, dir, rt] = &w[..] else {
        panic!("{w:?}")
    };
    let procs: Vec<Proc> = std::iter::once(master.as_str())
        .chain(servers.split(','))
        .map(|p| Proc::of(p.parse().unwrap()).expect("running"))
        .collect();
    assert_eq!(procs.len(), 2, "one connection, one server side: {w:?}");
    helper.0.kill().unwrap();
    helper.0.wait().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while procs.iter().any(Proc::alive) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let left: Vec<u32> = procs.iter().filter(|p| p.alive()).map(|p| p.pid).collect();
    for p in procs.iter().filter(|p| p.alive()) {
        let _ = Command::new("kill")
            .args(["-KILL", &p.pid.to_string()])
            .status();
    }
    // its `Drop`s did not run: remove what they left
    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::remove_dir_all(rt);
    assert!(left.is_empty(), "{left:?} outlived the killed test process");
}

/// A server that goes away while a shared connection is open: the
/// connection ends and removes its socket (closed, not stale); nothing
/// logs in until `connect`, which opens a new one.
#[test]
fn a_connection_whose_server_went_away_is_closed_and_connect_reopens_it() {
    let Some(r) = rig(60) else { return };
    r.ssh.connect(&r.host, false).unwrap();
    let master = Proc::of(r.ssh.master_pid(&r.host).unwrap()).unwrap();
    assert_eq!(r.server.servers().len(), 1);
    assert_eq!(r.server.end_servers(), 1);
    wait_until("the connection to end", Duration::from_secs(5), || {
        !master.alive()
    });
    assert!(!r.ssh.control_path(&r.host).unwrap().exists());
    assert_eq!(r.ssh.check(&r.host).unwrap(), Check::Closed);
    let e = r
        .ssh
        .run(&r.host, &strings(&["version"]), None, None)
        .unwrap_err();
    assert!(matches!(e, SshError::NotConnected(_)), "{e:?}");
    assert_eq!(r.server.logins(), 1);
    assert_eq!(r.ssh.connect(&r.host, false).unwrap(), Connected::Opened);
    assert_eq!(r.server.logins(), 2);
    let out = r
        .ssh
        .run(&r.host, &strings(&["version"]), None, None)
        .unwrap();
    assert!(out.stdout.starts_with("agent-swarm "), "{out:?}");
    assert!(r.ssh.disconnect(&r.host).unwrap());
}

/// Dropping the server (as a test that fails half-way does) ends every
/// connection it has, both ends, and what runs in them.
#[test]
fn dropping_the_server_leaves_nothing_running() {
    let Some(r) = rig(60) else { return };
    r.ssh.connect(&r.host, false).unwrap();
    let master = Proc::of(r.ssh.master_pid(&r.host).unwrap()).unwrap();
    // a remote command that would run on
    let (ssh, host) = (r.ssh.clone(), r.host.clone());
    let call = std::thread::spawn(move || ssh.run_line(&host, "sleep 30", None, None));
    let comm = |p: &Proc| std::fs::read_to_string(format!("/proc/{}/comm", p.pid));
    wait_until("the command to run", Duration::from_secs(10), || {
        r.server
            .processes()
            .iter()
            .any(|p| comm(p).is_ok_and(|c| c.trim() == "sleep"))
    });
    assert_eq!(r.server.servers().len(), 1);
    // the server side, its watcher, its session process and the command
    let running = r.server.processes();
    assert!(running.len() >= 3, "{running:?}");
    let Rig { server, .. } = r;
    let t = Instant::now();
    drop(server);
    assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
    assert!(!master.alive());
    let left: Vec<&Proc> = running.iter().filter(|p| p.alive()).collect();
    assert!(left.is_empty(), "{left:?}");
    let r = call.join().unwrap();
    assert!(r.is_err() || r.is_ok_and(|o| o.code != Some(0)));
}

/// R13: a session of the private server has the server's own `HOME`, not
/// the user's (nothing from the real home's startup files is wanted).
#[test]
fn sessions_of_the_private_server_have_a_home_of_their_own() {
    let Some(r) = rig(60) else { return };
    r.ssh.connect(&r.host, false).unwrap();
    let out = r
        .ssh
        .run_line(&r.host, "printf '%s' \"$HOME\"", None, None)
        .unwrap();
    assert_eq!(out.stdout, r.server.home().to_string_lossy(), "{out:?}");
    assert!(r.ssh.disconnect(&r.host).unwrap());
}

/// R6: a `LocalForward` in the user's ssh config is not set up by
/// agent-swarm's connections: its port stays free for the user's own ssh,
/// and with `ExitOnForwardFailure yes` a direct login works while another
/// program holds the port.
#[test]
fn the_port_forwards_of_the_users_config_are_left_alone() {
    let Some(r) = rig(60) else { return };
    let host = Remote {
        name: "forwards".into(),
        dest: "forwards".into(),
        bin: r.host.bin.clone(),
    };
    let port = r.server.forward_port;
    assert_eq!(r.ssh.connect(&host, false).unwrap(), Connected::Opened);
    // (binding, not connecting: the test binary opens no connection)
    let held = std::net::TcpListener::bind(("127.0.0.1", port));
    assert!(
        held.is_ok(),
        "the shared connection took the forward's port {port}: {held:?}"
    );
    let out = r.ssh.run_line(&host, "echo shared", None, None).unwrap();
    assert_eq!(out.stdout, "shared\n", "{out:?}");
    assert!(r.ssh.disconnect(&host).unwrap());
    // a direct login (no connection sharing) while the port is held
    let out = Command::new(r.ssh.binary())
        .args(r.ssh.direct_args(&host, "echo direct", false))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(
        (
            String::from_utf8_lossy(&out.stdout).as_ref(),
            out.status.code()
        ),
        ("direct\n", Some(0)),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    drop(held);
}

/// R6: in a terminal over the shared connection, a line that starts with
/// `~.` reaches the remote command (with ssh's default escape character
/// it would end the connection's session).
#[test]
fn a_tilde_line_typed_into_a_terminal_reaches_the_remote() {
    let Some(r) = rig(60) else { return };
    r.ssh.connect(&r.host, false).unwrap();
    let cmd = r
        .ssh
        .foreground_command(&r.host, "cat; echo CAT-ENDED", true)
        .unwrap();
    let line: Vec<String> = std::iter::once(cmd.get_program())
        .chain(cmd.get_args())
        .map(|a| ssh_fixture::q(&a.to_string_lossy()))
        .collect();
    let body = format!("{}; echo \"SSH-RC=$?\"", line.join(" "));
    let t = ssh_fixture::Terminal::run(&r.remote, "xterm-256color", &body);
    // each line typed comes back twice, whole: the terminal's echo and
    // cat's copy. The next line is typed only after both, so that a late
    // copy is never glued to the echo of the next line.
    let lines = |s: &str, want: &str| s.lines().filter(|l| l.trim_end() == want).count();
    // the remote `cat` copies a line once it runs: a new line per try, so
    // that two echoes are not taken for an echo and a copy
    let deadline = Instant::now() + Duration::from_secs(20);
    for n in 0.. {
        let ready = format!("ready-{n}-$((1+1))");
        t.keys(&[&ready], true);
        t.keys(&["Enter"], false);
        std::thread::sleep(Duration::from_millis(300));
        let s = t.screen();
        if lines(&s, &ready) >= 2 {
            break;
        }
        assert!(Instant::now() < deadline, "cat never answered:\n{s}");
    }
    let mut s = String::new();
    for line in ["~.", "after-tilde"] {
        t.keys(&[line], true);
        t.keys(&["Enter"], false);
        let deadline = Instant::now() + Duration::from_secs(10);
        s = loop {
            let s = t.screen();
            if s.contains("SSH-RC=") || lines(&s, line) >= 2 {
                break s;
            }
            assert!(Instant::now() < deadline, "no copy of {line:?}:\n{s}");
            std::thread::sleep(Duration::from_millis(50));
        };
        if s.contains("SSH-RC=") {
            break;
        }
    }
    assert!(!s.contains("SSH-RC="), "the session ended:\n{s}");
    t.keys(&["C-d"], false);
    let s = t.wait_for("SSH-RC=", Duration::from_secs(10));
    assert!(s.contains("CAT-ENDED") && s.contains("SSH-RC=0"), "{s}");
    drop(t);
    assert!(r.ssh.disconnect(&r.host).unwrap());
}

/// The fixture ends only its own processes: a child whose pid went to
/// another process between the snapshot of `/proc` and the read of its
/// start time is left out (here the reader says that 200's parent is now
/// 1, with a new start time).
#[test]
fn a_pid_reused_after_the_snapshot_is_not_taken_for_a_child() {
    let roots = [Proc {
        pid: 100,
        start: "10".into(),
    }];
    let read = |pid: u32| match pid {
        100 => Some((1, "10".to_string())),
        200 => Some((1, "99".to_string())),
        _ => None,
    };
    let found = ssh_fixture::descendants(&roots, &[(200, 100)], read);
    assert_eq!(found, roots);
    // a parent whose pid was reused after its child was read admits no
    // child either
    let read = |pid: u32| match pid {
        100 => Some((1, "11".to_string())),
        200 => Some((100, "20".to_string())),
        _ => None,
    };
    let found = ssh_fixture::descendants(&roots, &[(200, 100)], read);
    assert_eq!(found, roots);
    // a real child is found, and its children
    let read = |pid: u32| match pid {
        100 => Some((1, "10".to_string())),
        200 => Some((100, "20".to_string())),
        300 => Some((200, "30".to_string())),
        _ => None,
    };
    let found = ssh_fixture::descendants(&roots, &[(300, 200), (200, 100)], read);
    let pids: Vec<u32> = found.iter().map(|p| p.pid).collect();
    assert_eq!(pids, [100, 200, 300]);
}

/// The same for the clients found by their arguments: a process whose
/// start time changed between the first read and the end (its pid went to
/// another process) is left out.
#[test]
fn a_pid_reused_while_its_arguments_are_read_is_left_out() {
    use std::cell::Cell;
    let cfg = Path::new("/tmp/as1-1/ssh_config");
    let cmdline = |_| Some(b"ssh\0-F\0/tmp/as1-1/ssh_config\0probe\0".to_vec());
    let comm = |_| Some("ssh\n".to_string());
    let reads = Cell::new(0);
    let start = |_| {
        reads.set(reads.get() + 1);
        Some(reads.get().to_string())
    };
    assert!(ssh_fixture::clients_with_config(&[200], cfg, start, cmdline, comm).is_empty());
    let found = ssh_fixture::clients_with_config(&[200], cfg, |_| Some("5".into()), cmdline, comm);
    assert_eq!(found.iter().map(|p| p.pid).collect::<Vec<_>>(), [200]);
}

/// Dropping the server ends only its ssh clients: a program that merely
/// has the `ssh_config` path as an argument (an editor someone opened it
/// in) is left alone.
#[test]
fn dropping_the_server_leaves_other_programs_with_its_config_alone() {
    let Some(server) = SshServer::start() else {
        return;
    };
    let cfg = server.ssh_config_file();
    // `read` is built in: the shell itself waits (on its stdin, held open
    // here), keeps its arguments and starts no child
    let mut other = Command::new("/bin/sh")
        .args(["-c", "read -r line", "x"])
        .arg(&cfg)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let want = format!("x\0{}\0", cfg.display());
    wait_until("the shell to run", Duration::from_secs(5), || {
        std::fs::read(format!("/proc/{}/cmdline", other.id()))
            .is_ok_and(|c| String::from_utf8_lossy(&c).ends_with(&want))
    });
    let p = Proc::of(other.id()).unwrap();
    drop(server);
    let alive_after = p.alive();
    let _ = other.kill();
    let _ = other.wait();
    assert!(
        alive_after,
        "the fixture ended a program that is no ssh client"
    );
}

/// ssh starts a `ProxyCommand` with `$SHELL -c`: the fixture's clients run
/// with `SHELL=/bin/sh`, so the developer's own shell (fish, zsh) and its
/// startup files do not run for each test connection.
#[test]
fn the_fixtures_connections_run_with_shell_bin_sh() {
    let Some(r) = rig(60) else { return };
    r.ssh.connect(&r.host, false).unwrap();
    let master = r.ssh.master_pid(&r.host).unwrap();
    let environ = std::fs::read(format!("/proc/{master}/environ")).unwrap();
    let shells: Vec<String> = environ
        .split(|&b| b == 0)
        .filter(|v| v.starts_with(b"SHELL="))
        .map(|v| String::from_utf8_lossy(v).into_owned())
        .collect();
    assert_eq!(shells, ["SHELL=/bin/sh"], "the shared connection's SHELL");
    assert!(r.ssh.disconnect(&r.host).unwrap());
}

/// With the real ssh: `ControlMaster yes` in `[ssh] args` (where a user's
/// own config could put it too) makes a `-O` command log in by itself
/// unless the guard comes first. Check and disconnect use the open
/// connection, and the server sees one login only.
#[test]
fn a_control_master_yes_in_the_users_arguments_changes_nothing() {
    let Some(r) = rig(60) else { return };
    let rt = ShortDir::new();
    let mut cfg = r.server.ssh_config(60);
    cfg.args
        .extend(["-o".to_string(), "ControlMaster=yes".to_string()]);
    let ssh = Ssh::new(&cfg, rt.path());
    assert_eq!(ssh.check(&r.host).unwrap(), Check::Closed);
    assert_eq!(ssh.connect(&r.host, false).unwrap(), Connected::Opened);
    assert_eq!(r.server.logins(), 1);
    assert_eq!(ssh.check(&r.host).unwrap(), Check::Open);
    let pid = ssh.master_pid(&r.host).expect("master pid");
    let out = ssh
        .run(&r.host, &strings(&["version"]), None, None)
        .unwrap();
    assert!(out.success(), "{out:?}");
    assert!(ssh.disconnect(&r.host).unwrap());
    assert!(!ssh.control_path(&r.host).unwrap().exists());
    wait_until("the connection to end", Duration::from_secs(5), || {
        !alive(pid)
    });
    assert_eq!(ssh.check(&r.host).unwrap(), Check::Closed);
    assert_eq!(r.server.logins(), 1, "{}", r.server.log());
}

/// [`rig`]'s client with the channel (`[ssh] channel`, on by default
/// outside the fixtures).
fn with_channel(r: &Rig, idle_exit_s: u64) -> Ssh {
    let cfg = agent_swarm::core::config::SshConfig {
        channel: true,
        ..r.server.ssh_config(idle_exit_s)
    };
    Ssh::new(&cfg, r._rt.path()).with_channel()
}

#[test]
fn the_channel_carries_calls_over_one_session_of_the_shared_connection() {
    let Some(r) = rig(60) else { return };
    let w = r.remote.work.to_string_lossy().into_owned();
    r.remote.run(&["add", &w, "-t", "getaway", "-g", "herald"]);
    let ssh = with_channel(&r, 60);
    ssh.connect(&r.host, false).unwrap();
    assert_eq!(r.server.logins(), 1);
    assert!(!ssh.channel_open(&r.host));

    let direct = api::fetch(&r.ssh, &r.host, &GroupSelection::All).unwrap();
    for _ in 0..20 {
        let s = api::fetch(&ssh, &r.host, &GroupSelection::All).unwrap();
        assert_eq!(s.sessions, direct.sessions);
    }
    assert!(ssh.channel_open(&r.host));
    let out = ssh
        .run(&r.host, &strings(&["version"]), None, None)
        .unwrap();
    assert_eq!(
        out.stdout.trim(),
        format!("agent-swarm {}", env!("CARGO_PKG_VERSION"))
    );
    // an unknown command's exit status and message, as a call by itself
    // gives them
    let out = ssh
        .run(&r.host, &strings(&["session", "show", "nope"]), None, None)
        .unwrap();
    assert_eq!(out.code, Some(1));
    assert!(out.stderr.contains("nope"), "{out:?}");
    // no login of its own
    assert_eq!(r.server.logins(), 1);
    // exactly one `api serve` there
    let serving = processes_with(&format!("{} api serve", r.host.bin));
    assert_eq!(serving.len(), 1, "{serving:?}");

    // the channel keeps the connection in use: it outlives idle_exit_s
    // without a single check
    assert!(ssh.disconnect(&r.host).unwrap());
    assert!(!ssh.channel_open(&r.host));
    wait_until("api serve there to end", Duration::from_secs(10), || {
        processes_with(&format!("{} api serve", r.host.bin)).is_empty()
    });
    assert!(matches!(
        api::fetch(&ssh, &r.host, &GroupSelection::All),
        Err(SshError::NotConnected(_))
    ));
}

#[test]
fn a_killed_connection_ends_the_channel_and_a_new_one_is_opened_after_connect() {
    let Some(r) = rig(60) else { return };
    let ssh = with_channel(&r, 60);
    ssh.connect(&r.host, false).unwrap();
    api::fetch(&ssh, &r.host, &GroupSelection::All).unwrap();
    assert!(ssh.channel_open(&r.host));
    kill_master(&r, &r.host);
    // the channel's client ends with its connection
    wait_until("the channel to end", Duration::from_secs(10), || {
        !ssh.channel_open(&r.host)
    });
    let e = api::fetch(&ssh, &r.host, &GroupSelection::All).unwrap_err();
    assert!(matches!(e, SshError::NotConnected(_)), "{e:?}");
    wait_until("api serve there to end", Duration::from_secs(10), || {
        processes_with(&format!("{} api serve", r.host.bin)).is_empty()
    });
    // connected again: calls work at once (by themselves while the
    // channel that ended young is not tried again), never an error
    assert_eq!(ssh.connect(&r.host, false).unwrap(), Connected::Opened);
    for _ in 0..3 {
        api::fetch(&ssh, &r.host, &GroupSelection::All).unwrap();
    }
    ssh.close_channels();
    ssh.disconnect(&r.host).unwrap();
}

#[test]
fn a_connection_killed_while_a_channel_call_waits_fails_it_as_not_connected() {
    let Some(r) = rig(60) else { return };
    let ssh = with_channel(&r, 60);
    ssh.connect(&r.host, false).unwrap();
    api::fetch(&ssh, &r.host, &GroupSelection::All).unwrap();
    // a call in progress (or just answered) when the connection is killed
    let waiting = {
        let (ssh, host) = (ssh.clone(), r.host.clone());
        std::thread::spawn(move || {
            ssh.try_run(
                &host,
                &strings(&["completion", "bash"]),
                None,
                Some(Duration::from_secs(30)),
            )
        })
    };
    // (whether it had answered already or not, the result is one of two)
    kill_master(&r, &r.host);
    match waiting.join().unwrap() {
        Ok(out) => assert_eq!(out.code, Some(0)),
        Err(e) => {
            assert!(e.started);
            assert!(
                matches!(e.error, SshError::NotConnected(_)),
                "{:?}",
                e.error
            );
        }
    }
    wait_until("the channel to end", Duration::from_secs(10), || {
        !ssh.channel_open(&r.host)
    });
}

#[test]
fn closing_the_channels_leaves_the_connection_open_and_nothing_running_there() {
    let Some(r) = rig(60) else { return };
    let ssh = with_channel(&r, 60);
    ssh.connect(&r.host, false).unwrap();
    api::fetch(&ssh, &r.host, &GroupSelection::All).unwrap();
    ssh.close_channels();
    assert!(!ssh.channel_open(&r.host));
    wait_until("api serve there to end", Duration::from_secs(10), || {
        processes_with(&format!("{} api serve", r.host.bin)).is_empty()
    });
    assert!(ssh.connected(&r.host));
    // and the next call opens a new one... not at once (it ended young);
    // it still answers
    api::fetch(&ssh, &r.host, &GroupSelection::All).unwrap();
    ssh.close_channels();
    ssh.disconnect(&r.host).unwrap();
}

/// How long a call takes each way, printed (`--nocapture`): the channel
/// saves the session and the login shell of every call.
#[test]
fn the_channel_is_not_slower_than_a_call_by_itself() {
    let Some(r) = rig(60) else { return };
    let ssh = with_channel(&r, 60);
    ssh.connect(&r.host, false).unwrap();
    api::fetch(&ssh, &r.host, &GroupSelection::All).unwrap();
    api::fetch(&r.ssh, &r.host, &GroupSelection::All).unwrap();
    let time = |ssh: &Ssh| {
        let mut all: Vec<Duration> = (0..15)
            .map(|_| {
                let t = Instant::now();
                api::fetch(ssh, &r.host, &GroupSelection::All).unwrap();
                t.elapsed()
            })
            .collect();
        all.sort();
        all[all.len() / 2]
    };
    let by_itself = time(&r.ssh);
    let channel = time(&ssh);
    println!("median fetch: by itself {by_itself:?}, over the channel {channel:?}");
    assert!(
        channel <= by_itself + Duration::from_millis(20),
        "by itself {by_itself:?}, over the channel {channel:?}"
    );
    ssh.close_channels();
    ssh.disconnect(&r.host).unwrap();
}
