//! `host` commands and `-H` against a real, private OpenSSH server
//! (`tests/common/ssh.rs`; `sshd -i` through the client's `ProxyCommand`,
//! no daemon and no TCP): what only real OpenSSH shows (a
//! held connection outliving `idle_exit_s`, the guard, an attach through
//! a real terminal with `-tt`). Every test skips itself when the server
//! cannot run here; no real machine and no `~/.ssh` is used (`-F`).
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;
#[path = "common/ssh.rs"]
mod ssh_fixture;

use std::path::Path;
use std::process::{Output, Stdio};
use std::time::{Duration, Instant};

use agent_swarm::core::ssh::{Remote, Ssh};
use common::{Env, secs, wait_until};
use serde_json::Value;
use ssh_fixture::{
    KillOnDrop, Lines, ShortDir, SshServer, Terminal, q, remote_wrapper, ssh_toml, wait_exit,
};

/// A server, a remote installation reached through it (`[hosts.probe]`)
/// and a viewer installation whose binary is the client.
struct Rig {
    server: SshServer,
    remote: Env,
    viewer: Env,
    rt: ShortDir,
}

fn rig(idle_exit_s: u64) -> Option<Rig> {
    let server = SshServer::start()?;
    let remote = Env::new();
    let bin = remote.root.path().join("home/bin/agent-swarm");
    remote_wrapper(&remote, &bin);
    let rt = ShortDir::new();
    let hosts = format!(
        "[hosts.probe]\nbin = {:?}\n[hosts.badkey]\nbin = {:?}\n",
        bin.to_string_lossy(),
        bin.to_string_lossy()
    );
    let mut viewer = Env::with_config(&format!(
        "{}{hosts}",
        ssh_toml(&server.ssh_config(idle_exit_s))
    ));
    viewer.runtime = rt.path().to_path_buf();
    Some(Rig {
        server,
        remote,
        viewer,
        rt,
    })
}

impl Rig {
    fn ssh(&self) -> (Ssh, Remote) {
        let cfg = agent_swarm::core::Config::load(&self.viewer.paths().config_file()).unwrap();
        (
            Ssh::new(&cfg.ssh, self.rt.path()),
            Remote::from_config(&cfg, "probe").unwrap(),
        )
    }

    fn socket(&self) -> std::path::PathBuf {
        self.rt.path().join("ssh/probe.sock")
    }
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn code(env: &Env, args: &[&str], code: i32) -> Output {
    let o = env.output(args);
    assert_eq!(
        o.status.code(),
        Some(code),
        "agent-swarm {args:?}: expected exit {code}, got {}\nstdout: {}\nstderr: {}",
        o.status,
        out(&o),
        err(&o)
    );
    o
}

/// `sh -c script` with `env`'s environment (`Env::cmd`'s).
fn sh_in(env: &Env, script: &str) -> Output {
    let model = env.cmd();
    let mut c = std::process::Command::new("/bin/sh");
    for (k, v) in model.get_envs() {
        match v {
            Some(v) => c.env(k, v),
            None => c.env_remove(k),
        };
    }
    c.arg("-c")
        .arg(script)
        .current_dir(&env.work)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn alive(pid: u32) -> bool {
    Path::new(&format!("/proc/{pid}")).exists()
}

#[test]
fn host_commands_and_h_over_a_real_connection() {
    let Some(r) = rig(60) else { return };
    let v = &r.viewer;
    let w = r.remote.work.to_string_lossy().into_owned();
    r.remote.run(&["add", &w, "-t", "getaway", "-g", "herald"]);
    r.remote.run(&["add", &w, "-t", "loose"]);

    // nothing open, no terminal: no login, from any of them
    assert_eq!(v.json(&["host", "list"])[1]["connected"], false);
    code(v, &["host", "check", "probe"], 1);
    code(v, &["host", "groups", "probe"], 1);
    let o = code(v, &["-H", "probe", "list"], 255);
    assert!(err(&o).contains("not connected to probe"), "{}", err(&o));
    assert_eq!(r.server.logins(), 0);

    let o = code(v, &["host", "connect", "probe", "--no-hold"], 0);
    assert_eq!(out(&o), "connected to probe\n");
    assert_eq!(r.server.logins(), 1);
    let (ssh, host) = r.ssh();
    let pid = ssh.master_pid(&host).unwrap();
    assert_eq!(v.json(&["host", "list"])[1]["connected"], true);

    let c = &v.json(&["host", "check", "probe"])[0];
    assert_eq!(c["ok"], true, "{c:#}");
    assert_eq!(c["version"], env!("CARGO_PKG_VERSION"));
    assert!(c["rtt_ms"].as_f64().unwrap() < 5_000.0);
    let g = v.run(&["host", "groups", "probe"]);
    assert!(
        g.contains("herald  1 session") && g.contains("(ungrouped)  1 session"),
        "{g}"
    );

    let list: Value =
        serde_json::from_slice(&code(v, &["-H", "probe", "list", "--json"], 0).stdout).unwrap();
    assert_eq!(list.as_array().unwrap().len(), 2);
    let o = code(v, &["-H", "probe", "session", "show", "nobody"], 1);
    assert!(
        err(&o).contains("no session matches 'nobody'"),
        "{}",
        err(&o)
    );
    let o = code(v, &["-H", "probe", "--version"], 0);
    assert_eq!(
        out(&o).trim(),
        format!("agent-swarm {}", env!("CARGO_PKG_VERSION"))
    );
    // a `while read` loop: ssh reads its stdin whether or not the remote
    // command does; a command that does not read it must not get it
    let script = format!(
        "printf 'getaway\\nloose\\nnobody\\n' | while read s; do {} -H probe session show \"$s\" \
         >/dev/null 2>&1; echo \"did $s rc=$?\"; done",
        q(common::BIN)
    );
    let o = sh_in(v, &script);
    assert_eq!(
        out(&o),
        "did getaway rc=0\ndid loose rc=0\ndid nobody rc=1\n",
        "{}",
        err(&o)
    );
    // everything went over the one login
    assert_eq!(r.server.logins(), 1);

    let o = code(v, &["host", "disconnect", "probe"], 0);
    assert_eq!(out(&o), "disconnected probe\n");
    wait_until("the connection to end", secs(5), || !alive(pid));
    code(v, &["-H", "probe", "list"], 255);
    // a key the server refuses: the classified error, nothing left behind
    let e = err(&code(v, &["host", "connect", "badkey", "--no-hold"], 1));
    assert!(e.contains("login to badkey failed"), "{e}");
    assert!(!r.rt.path().join("ssh/badkey.sock").exists());
    assert_eq!(r.server.logins(), 1);
}

#[test]
fn a_held_connection_outlives_idle_exit_and_closes_on_ctrl_c() {
    let Some(r) = rig(3) else { return };
    let v = &r.viewer;
    // killed when dropped (before the rig), so a failure leaves nothing
    let mut child = KillOnDrop(
        v.cmd()
            .args(["host", "connect", "probe"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    // no read waits for ever
    let mut lines = Lines::new(child.stdout.take().unwrap());
    assert_eq!(lines.next().unwrap(), "connected to probe");
    assert!(lines.next().unwrap().starts_with("keeping probe open"));
    let (ssh, host) = r.ssh();
    let pid = ssh.master_pid(&host).unwrap();
    // more than twice idle_exit_s: still open (watched on disk; a check
    // from here would count as a use)
    let start = Instant::now();
    while start.elapsed() < secs(8) {
        assert!(r.socket().exists(), "closed after {:?}", start.elapsed());
        assert!(child.try_wait().unwrap().is_none());
        std::thread::sleep(Duration::from_millis(200));
    }
    let ok = std::process::Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .unwrap()
        .success();
    assert!(ok);
    let status = wait_exit(&mut child, secs(10));
    assert_eq!(status.code(), Some(0));
    assert_eq!(lines.collect::<Vec<_>>(), ["closed probe"]);
    wait_until("the connection to end", secs(5), || !alive(pid));
    assert!(!r.socket().exists());

    // --no-hold: it closes by itself after idle_exit_s without use
    code(v, &["host", "connect", "probe", "--no-hold"], 0);
    let pid = ssh.master_pid(&host).unwrap();
    let opened = Instant::now();
    wait_until("the idle connection to close", secs(15), || {
        !r.socket().exists()
    });
    assert!(opened.elapsed() >= secs(2), "{:?}", opened.elapsed());
    wait_until("the connection to end", secs(5), || !alive(pid));
    assert_eq!(r.server.logins(), 2);
}

#[test]
fn attach_gets_a_terminal_and_a_term_the_other_machine_knows() {
    let Some(r) = rig(60) else { return };
    let w = r.remote.work.to_string_lossy().into_owned();
    r.remote.run(&["add", &w, "-t", "getaway"]);
    r.remote.run(&["session", "start", "getaway"]);
    r.remote.wait_status("getaway", "idle", secs(15));
    let v = &r.viewer;
    code(v, &["host", "connect", "probe", "--no-hold"], 0);
    // a TERM no terminfo knows (like xterm-ghostty on a machine without
    // it): tmux there would refuse it
    let body = format!(
        "{} -H probe session attach getaway --no-start; echo \"ATTACH-RC=$?\"",
        q(common::BIN)
    );
    let t = Terminal::run(v, "no-such-terminal-agent-swarm", &body);
    // the remote session's pane, through ssh -tt
    std::thread::sleep(Duration::from_millis(500));
    let deadline = Instant::now() + secs(20);
    loop {
        t.keys(&["echo attached-$((6*7))"], true);
        t.keys(&["Enter"], false);
        std::thread::sleep(Duration::from_millis(300));
        if t.screen().contains("attached-42") {
            break;
        }
        assert!(Instant::now() < deadline, "never attached:\n{}", t.screen());
    }
    assert!(!t.screen().contains("ATTACH-RC="), "{}", t.screen());
    r.remote.wait_output("getaway", "attached-42", secs(10));
    // detach (the other machine's detach key): the command ends with 0
    t.keys(&["C-q"], false);
    let s = t.wait_for("ATTACH-RC=", secs(20));
    assert!(s.contains("ATTACH-RC=0"), "{s}");
    // still the one login; the session runs on
    assert_eq!(r.server.logins(), 1);
    assert!(r.remote.json(&["list"])[0]["status"] != "stopped");

    // without a terminal there is none: attach says so, like locally
    let o = code(v, &["-H", "probe", "session", "attach", "getaway"], 1);
    assert!(err(&o).contains("interactive terminal"), "{}", err(&o));
    let (ssh, host) = r.ssh();
    ssh.disconnect(&host).unwrap();
}

/// Over real OpenSSH: a message file read here reaches the session there
/// on stdin; a remote command ended by a signal exits 128 + the signal
/// here (not ssh's 255); the ungrouped sessions chosen while there are
/// none are not reported missing.
#[test]
fn h_message_files_exit_statuses_and_groups_over_a_real_connection() {
    let Some(r) = rig(60) else { return };
    let v = &r.viewer;
    let w = r.remote.work.to_string_lossy().into_owned();
    r.remote.run(&["add", &w, "-t", "getaway", "-g", "herald"]);
    r.remote.run(&["session", "start", "getaway"]);
    let sig = r.remote.root.path().join("home/bin/sig");
    ssh_fixture::write_script(
        &sig,
        "#!/bin/sh\n[ \"$1\" = \"--probe\" ] && exit 0\nkill -TERM $$\n",
    );
    let file = v.paths().config_file();
    let text = std::fs::read_to_string(&file).unwrap();
    std::fs::write(
        &file,
        format!(
            // (the server's alias: no other name is ever looked up)
            "{text}[hosts.sig]\nssh = \"probe\"\nbin = {:?}\n",
            sig.to_string_lossy()
        ),
    )
    .unwrap();
    code(
        v,
        &[
            "host", "groups", "probe", "--group", "", "--group", "herald",
        ],
        0,
    );
    code(v, &["host", "connect", "probe", "sig", "--no-hold"], 0);

    let msg = v.root.path().join("msg.txt");
    std::fs::write(&msg, "echo over-real-$((3*14))\n").unwrap();
    code(
        v,
        &[
            "-H",
            "probe",
            "session",
            "send",
            "getaway",
            "--message-file",
            &msg.to_string_lossy(),
        ],
        0,
    );
    r.remote.wait_output("getaway", "over-real-42", secs(15));
    code(v, &["-H", "sig", "list"], 128 + 15);

    let j: Value =
        serde_json::from_slice(&code(v, &["--json", "host", "groups", "probe"], 0).stdout).unwrap();
    assert_eq!(j["missing"], serde_json::json!([]), "{j:#}");
    let c: Value =
        serde_json::from_slice(&code(v, &["--json", "host", "check", "probe"], 0).stdout).unwrap();
    assert_eq!(c[0]["missing_groups"], serde_json::json!([]), "{c:#}");
    let t = out(&code(v, &["host", "check", "probe"], 0));
    assert!(!t.contains("does not exist there"), "{t}");
    // two connections, one login each
    assert_eq!(r.server.logins(), 2);
    code(v, &["host", "disconnect", "--all"], 0);
}
