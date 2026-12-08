//! `host setup` end to end over the fake `ssh` (no network): a viewer and
//! one installation playing the other machine.
//!
//! **The developer's own setup must survive these tests.** The viewer and
//! the remote have private `HOME`s; every test that lets the remote shell
//! look a name up gives it a `PATH` without the real home
//! ([`Rig::private_path`]); keys are only made and read in the viewer's
//! private `HOME`. [`LiveGuard`] checks that the real
//! `~/.local/bin/agent-swarm` and the real default keys were not touched
//! (by their metadata: nothing of `~/.ssh` is read).
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;
#[path = "common/ssh.rs"]
mod ssh_fixture;

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use agent_swarm::core::config::{Config, ConnectMode, HostGroups, SshConfig};
use agent_swarm::core::ssh::{Remote, Ssh};
use common::{Env, secs, wait_until};
use ssh_fixture::{FakeSsh, ShortDir, Terminal, processes_with, q, remote_wrapper, ssh_toml};

/// A remote with sessions in `work` (two) and one ungrouped.
fn remote_env() -> Env {
    let r = Env::new();
    let w = r.work.to_string_lossy().into_owned();
    r.run(&["add", &w, "-t", "build", "-g", "work"]);
    r.run(&["add", &w, "-t", "shell", "-g", "work"]);
    r.run(&["add", &w, "-t", "loose"]);
    r
}

struct Rig {
    remote: Env,
    fake: FakeSsh,
    viewer: Env,
    rt: ShortDir,
    /// Local files to send or offer (`--from`, `--key`).
    src: tempfile::TempDir,
    /// Checked when the rig is dropped.
    live: LiveGuard,
}

/// The fake never reaches the real installation: a command that names
/// the real home's `.local/` or `.cargo/`, or a `PATH` there that holds
/// them, is refused before anything runs (the commands here only print,
/// should that guard ever fail).
#[test]
fn the_fake_refuses_the_real_installation() {
    let Some(home) = std::env::var("HOME")
        .ok()
        .filter(|h| h.starts_with('/') && !h.trim_end_matches('/').is_empty())
    else {
        return;
    };
    let home = home.trim_end_matches('/').to_string();
    let r = rig();
    let run = |args: &[&str]| {
        let mut a = vec!["-o", "ControlPath=none", "--", "lab"];
        a.extend_from_slice(args);
        std::process::Command::new(&r.fake.binary)
            .args(&a)
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap()
    };
    for dir in [".local", ".cargo"] {
        let o = run(&["echo", &format!("{home}/{dir}/bin/agent-swarm")]);
        assert_eq!(o.status.code(), Some(254), "{o:?}");
        assert!(o.stdout.is_empty(), "{o:?}");
    }
    r.fake
        .set_remote_path(Some(&format!("{home}/.local/bin:/usr/bin:/bin")));
    let o = run(&["echo", "ran"]);
    assert_eq!(o.status.code(), Some(254), "{o:?}");
    // the default and a private `PATH` hold nothing of it: commands run
    r.fake.set_remote_path(None);
    let o = run(&["echo", "ran"]);
    assert_eq!(
        (o.status.code(), &o.stdout[..]),
        (Some(0), &b"ran\n"[..]),
        "{o:?}"
    );
    r.private_path(&[]);
    let o = run(&["echo", "ran"]);
    assert_eq!(
        (o.status.code(), &o.stdout[..]),
        (Some(0), &b"ran\n"[..]),
        "{o:?}"
    );
}

/// No `[hosts]` yet: a fresh viewer.
fn rig() -> Rig {
    rig_with(|_| {})
}

/// [`rig`] with `[ssh]` changed by `f`.
fn rig_with(f: impl FnOnce(&mut SshConfig)) -> Rig {
    let remote = remote_env();
    let fake = FakeSsh::new(&remote);
    let rt = ShortDir::new();
    let mut cfg = fake.ssh_config(10_000);
    f(&mut cfg);
    let mut viewer = Env::with_config(&ssh_toml(&cfg));
    viewer.runtime = rt.path().to_path_buf();
    let r = Rig {
        remote,
        fake,
        viewer,
        rt,
        src: tempfile::tempdir().unwrap(),
        live: LiveGuard::new(),
    };
    // Every test starts with a private `PATH` there (a test adds its own
    // directories with another `private_path`), whatever it expects
    // setup to reach.
    r.private_path(&[]);
    r
}

impl Drop for Rig {
    /// The real installation and keys did not change during the test.
    fn drop(&mut self) {
        if !std::thread::panicking() {
            self.live.check();
        }
    }
}

impl Rig {
    fn config(&self) -> Config {
        Config::load(&self.viewer.paths().config_file()).unwrap()
    }

    fn config_text(&self) -> String {
        std::fs::read_to_string(self.viewer.paths().config_file()).unwrap()
    }

    fn connected(&self, name: &str) -> bool {
        let cfg = self.config();
        Ssh::new(&cfg.ssh, self.rt.path()).connected(&Remote::from_config(&cfg, name).unwrap())
    }

    /// Whether any connection was ever opened.
    fn connected_any(&self) -> bool {
        self.fake
            .calls()
            .iter()
            .any(|c| c.contains("ControlMaster=yes"))
    }

    fn disconnect(&self, name: &str) {
        let _ = self.viewer.output(&["host", "disconnect", name]);
    }

    fn remote_home(&self) -> PathBuf {
        self.remote.root.path().join("home")
    }

    /// The viewer's (private) `HOME`.
    fn viewer_home(&self) -> PathBuf {
        self.viewer.root.path().join("home")
    }

    /// Calls that sent a file (`host install`).
    fn sends(&self) -> usize {
        self.fake
            .calls()
            .iter()
            .filter(|c| c.contains("cat >"))
            .count()
    }

    /// A remote `PATH` of `dirs` (inside the test's directories), then
    /// the system's; none of them may hold an agent-swarm.
    fn private_path(&self, dirs: &[&Path]) {
        let mut parts: Vec<String> = dirs
            .iter()
            .map(|d| {
                assert!(
                    d.starts_with(self.remote.root.path()) || d.starts_with(self.src.path()),
                    "{}",
                    d.display()
                );
                d.to_string_lossy().into_owned()
            })
            .collect();
        parts.extend(["/usr/bin".to_string(), "/bin".to_string()]);
        // `host check`'s search looks in /usr/local/bin too
        for sys in [
            "/usr/bin/agent-swarm",
            "/bin/agent-swarm",
            "/usr/local/bin/agent-swarm",
        ] {
            assert!(
                !Path::new(sys).exists(),
                "{sys} exists: these tests would find agent-swarm there"
            );
        }
        self.fake.set_remote_path(Some(&parts.join(":")));
    }

    /// `host setup <args>` (already quoted for sh) in a terminal; `RC=` is
    /// shown when it ends.
    fn in_terminal(&self, args: &str) -> Terminal {
        let shell = format!(
            "{bin} host setup {args}; echo \"RC=$?\"\n",
            bin = q(common::BIN)
        );
        Terminal::run(&self.viewer, "xterm-256color", &shell)
    }

    /// A file in [`Rig::src`] with `text`.
    fn src_file(&self, name: &str, text: &str) -> PathBuf {
        let p = self.src.path().join(name);
        std::fs::write(&p, text).unwrap();
        p
    }
}

fn out(o: &Output) -> String {
    format!(
        "{}\n--- stderr ---\n{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

/// The real `~/.local/bin/agent-swarm` (and every agent-swarm on `PATH`)
/// and the real default key files: their metadata before the test (never
/// their contents), compared by [`LiveGuard::check`].
struct LiveGuard {
    files: Vec<(PathBuf, Option<Stamp>)>,
}

/// Size, mtime (seconds, nanoseconds) and inode of a file.
type Stamp = (u64, i64, i64, u64);

impl LiveGuard {
    fn new() -> LiveGuard {
        let mut paths: Vec<PathBuf> = Vec::new();
        if let Some(h) = std::env::var_os("HOME") {
            let h = PathBuf::from(h);
            paths.push(h.join(".local/bin/agent-swarm"));
            for k in ["id_ed25519", "id_ed25519.pub", "authorized_keys"] {
                paths.push(h.join(".ssh").join(k));
            }
        }
        for d in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
            let p = d.join("agent-swarm");
            if !paths.contains(&p) {
                paths.push(p);
            }
        }
        let files = paths
            .into_iter()
            .map(|p| {
                let m = std::fs::symlink_metadata(&p)
                    .ok()
                    .map(|m| (m.len(), m.mtime(), m.mtime_nsec(), m.ino()));
                (p, m)
            })
            .collect();
        LiveGuard { files }
    }

    fn check(&self) {
        for (p, before) in &self.files {
            let now = std::fs::symlink_metadata(p)
                .ok()
                .map(|m| (m.len(), m.mtime(), m.mtime_nsec(), m.ino()));
            assert_eq!(&now, before, "{} changed during the test", p.display());
        }
    }
}

/// Write an executable file without a `#!` line and wait until `sh` can
/// run it (ETXTBSY while another test thread forks): it must answer
/// `--probe`.
fn write_plain(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    for _ in 0..200 {
        let o = Command::new("/bin/sh")
            .args(["-c", "\"$0\" --probe"])
            .arg(path)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        if o.status.success() {
            return;
        }
        assert!(
            String::from_utf8_lossy(&o.stderr).contains("busy"),
            "probe of {} failed: {o:?}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("could not execute {}", path.display());
}

/// An agent-swarm that says it is `version`: the remote's own, with its
/// version replaced in `version`, `version --json` and `api snapshot`. No
/// `#!` line: `host install` may replace it (a script with one is refused
/// as a wrapper); `sh` runs a file without one as a script.
fn pretend(r: &Rig, version: &str) -> String {
    let ours = env!("CARGO_PKG_VERSION");
    format!(
        "[ \"$1\" = \"--probe\" ] && exit 0\n\
         {real} \"$@\" | sed -e 's/\"version\": *\"{ours}\"/\"version\":\"{version}\"/' \
         -e 's/^agent-swarm {ours}$/agent-swarm {version}/'\n",
        real = q(&r.fake.remote_bin.to_string_lossy()),
    )
}

/// `ssh-keygen`, or `None` (the test is skipped, saying so).
fn ssh_keygen() -> Option<PathBuf> {
    let found = [
        "/usr/bin/ssh-keygen",
        "/bin/ssh-keygen",
        "/usr/local/bin/ssh-keygen",
    ]
    .iter()
    .map(PathBuf::from)
    .find(|p| p.is_file());
    if found.is_none() {
        eprintln!("skipping: no ssh-keygen");
    }
    found
}

/// A private ed25519 key without a passphrase at `path` (its `.pub` next
/// to it), made with `HOME` set to `home`.
fn make_key(keygen: &Path, home: &Path, path: &Path) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let o = Command::new(keygen)
        .args(["-q", "-t", "ed25519", "-N", "", "-C", "test@viewer", "-f"])
        .arg(path)
        .env("HOME", home)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(o.status.success(), "{o:?}");
}

/// Type and body of a public key line.
fn key_body(line: &str) -> String {
    line.split_whitespace()
        .take(2)
        .collect::<Vec<_>>()
        .join(" ")
}

const A_KEY: &str = "ssh-ed25519 AAAATEST me@laptop";

// ---------------------------------------------------------------------------
// The whole way, and again

#[test]
fn a_fresh_machine_is_set_up_with_the_defaults() {
    let r = rig();
    let o = r.viewer.output(&[
        "host",
        "setup",
        "lab",
        "--bin",
        "~/bin/agent-swarm",
        "--yes",
    ]);
    let s = out(&o);
    assert!(o.status.success(), "{s}");
    for want in [
        "[1/8] The machine",
        "lets you in with a key, without asking",
        "added [hosts.lab]",
        "connected",
        "tmux",
        "agent-swarm 0.1.0 answers there",
        "showing all",
        "connect = manual",
        "lab (ssh lab): ok",
        "lab is set up. Next:",
    ] {
        assert!(s.contains(want), "missing {want:?}:\n{s}");
    }
    let cfg = r.config();
    let h = &cfg.hosts["lab"];
    assert_eq!(h.groups, Some(HostGroups::All));
    assert_eq!(h.bin, "~/bin/agent-swarm");
    assert_eq!(h.connect, ConnectMode::Manual);
    assert!(r.connected("lab"));
    // the probe could ask nothing
    let direct = r.fake.direct();
    assert!(
        !direct.is_empty() && direct.iter().all(|d| d.starts_with("yes ")),
        "{direct:?}"
    );

    // again: nothing to do, still fine
    let o = r.viewer.output(&["host", "setup", "lab", "--yes"]);
    let s = out(&o);
    assert!(o.status.success(), "{s}");
    assert!(s.contains("is there already"), "{s}");
    assert!(s.contains("a connection is open already"), "{s}");
    assert!(s.contains("showing all (as chosen before)"), "{s}");
    r.disconnect("lab");
}

/// The probe may ask nothing whatever the user's ssh settings say: its
/// `BatchMode=yes` comes before `[ssh] args` (ssh keeps the first value of
/// an option), it uses no shared connection, takes no forwarding and no
/// `RemoteCommand`, and only runs `true`.
#[test]
fn the_probe_asks_nothing_and_shares_no_connection() {
    let r = rig();
    let o = r.viewer.output(&[
        "host",
        "setup",
        "lab",
        "--bin",
        "~/bin/agent-swarm",
        "--yes",
    ]);
    assert!(o.status.success(), "{}", out(&o));
    let calls = r.fake.calls();
    let probe = calls
        .iter()
        .find(|c| c.contains("BatchMode=yes") && c.contains("ControlPath=none"))
        .unwrap_or_else(|| panic!("no probe: {calls:?}"));
    assert!(
        probe.starts_with("-o LogLevel=INFO -o BatchMode=yes "),
        "{probe}"
    );
    let at = |needle: &str| {
        probe
            .find(needle)
            .unwrap_or_else(|| panic!("{needle} not in {probe}"))
    };
    assert!(at("BatchMode=yes") < at("-F "), "{probe}");
    for opt in [
        "ClearAllForwardings=yes",
        "RemoteCommand=none",
        "ControlMaster=no",
    ] {
        assert!(at(opt) < at("-F "), "{opt}: {probe}");
    }
    assert!(probe.ends_with(" -T -- lab true"), "{probe}");
    r.disconnect("lab");
}

#[test]
fn it_asks_and_has_no_json() {
    let r = rig();
    let e = r.viewer.run_fail(&["host", "setup", "lab"]);
    assert!(e.contains("asks questions") && e.contains("--yes"), "{e}");
    let e = r
        .viewer
        .run_fail(&["--json", "host", "setup", "lab", "--yes"]);
    assert!(e.contains("has no --json"), "{e}");
    let e = r.viewer.run_fail(&["host", "setup", "--yes"]);
    assert!(e.contains("--yes has no answer"), "{e}");
    let e = r.viewer.run_fail(&["host", "setup", "bad name", "--yes"]);
    assert!(e.contains("bad name"), "{e}");
    // a destination that would be an ssh option (given with `=`, past
    // clap, which refuses a value that starts with `-` otherwise)
    let e = r
        .viewer
        .run_fail(&["host", "setup", "lab", "--ssh=-oProxyCommand=x", "--yes"]);
    assert!(e.contains("-oProxyCommand=x"), "{e}");
    let e = r
        .viewer
        .run_fail(&["host", "setup", "lab", "--ssh", "-oProxyCommand=x", "--yes"]);
    assert!(e.contains("unexpected argument"), "{e}");
    assert!(r.config().hosts.is_empty());
    assert!(r.fake.calls().is_empty(), "{:?}", r.fake.calls());
}

#[test]
fn an_existing_entry_with_another_destination_is_refused() {
    let r = rig();
    r.viewer.run(&["host", "add", "lab", "--ssh", "me@a"]);
    let e = r
        .viewer
        .run_fail(&["host", "setup", "lab", "--ssh", "me@b", "--yes"]);
    assert!(e.contains("set up with ssh me@a already"), "{e}");
    assert!(r.fake.calls().is_empty(), "{:?}", r.fake.calls());
}

/// `--group`, `--all-groups`, `--connect` and `--bin` set what they say
/// without asking, also on a machine set up before; going back to manual
/// removes `connect` (the default applies).
#[test]
fn options_set_groups_connect_and_bin_without_asking() {
    let r = rig();
    let o = r.viewer.output(&[
        "host",
        "setup",
        "lab",
        "--bin",
        "~/bin/agent-swarm",
        "--group",
        "work",
        "--group",
        "",
        "--connect",
        "auto",
        "--yes",
    ]);
    let s = out(&o);
    assert!(o.status.success(), "{s}");
    assert!(!s.contains("Which of its groups"), "{s}");
    assert!(!s.contains("Connect to it whenever"), "{s}");
    assert!(s.contains("showing work, (ungrouped)"), "{s}");
    assert!(s.contains("connect = auto"), "{s}");
    let h = r.config().hosts["lab"].clone();
    assert_eq!(
        h.groups,
        Some(HostGroups::List(vec!["work".into(), String::new()]))
    );
    assert_eq!(h.connect, ConnectMode::Auto);

    // another agent-swarm there, every group, manual again
    remote_wrapper(&r.remote, &r.remote_home().join("other/agent-swarm"));
    let o = r.viewer.output(&[
        "host",
        "setup",
        "lab",
        "--bin",
        "~/other/agent-swarm",
        "--all-groups",
        "--connect",
        "manual",
        "--yes",
    ]);
    let s = out(&o);
    assert!(o.status.success(), "{s}");
    assert!(
        s.contains("is there already; set bin = \"~/other/agent-swarm\""),
        "{s}"
    );
    let h = r.config().hosts["lab"].clone();
    assert_eq!(h.bin, "~/other/agent-swarm");
    assert_eq!(h.groups, Some(HostGroups::All));
    assert_eq!(h.connect, ConnectMode::Manual);
    assert!(
        !r.config_text().contains("\nconnect = "),
        "{}",
        r.config_text()
    );
    r.disconnect("lab");
}

// ---------------------------------------------------------------------------
// Logging in

#[test]
fn without_a_terminal_a_login_that_asks_stops_before_anything_is_saved() {
    let r = rig();
    r.fake.set("refuse-key", true);
    let o = r.viewer.output(&["host", "setup", "lab", "--yes"]);
    let s = out(&o);
    assert!(!o.status.success(), "{s}");
    assert!(s.contains("does not let you in with a key"), "{s}");
    assert!(s.contains("needs a person at a terminal"), "{s}");
    assert!(r.config().hosts.is_empty(), "{s}");
    assert!(!r.connected_any());

    r.fake.set("refuse-key", false);
    r.fake.set("unknown-hostkey", true);
    let o = r.viewer.output(&["host", "setup", "lab", "--yes"]);
    let s = out(&o);
    assert!(!o.status.success(), "{s}");
    assert!(s.contains("host key is not known here yet"), "{s}");
    assert!(
        s.contains("accepting a host key needs a person at a terminal"),
        "{s}"
    );
    assert!(r.config().hosts.is_empty(), "{s}");
    // no login that could ask was made
    assert!(
        r.fake.direct().iter().all(|d| d.starts_with("yes ")),
        "{:?}",
        r.fake.direct()
    );
}

/// A host key that is not the known one stops the setup: nothing is saved
/// (not even a new `bin` of a machine set up before), no connection.
#[test]
fn a_changed_host_key_stops_before_anything_is_saved() {
    let r = rig();
    r.fake.set("changed-hostkey", true);
    let o = r.viewer.output(&["host", "setup", "lab", "--yes"]);
    let s = out(&o);
    assert!(!o.status.success(), "{s}");
    assert!(s.contains("is not the one known here"), "{s}");
    assert!(s.contains("ssh-keygen -R"), "{s}");
    assert!(r.config().hosts.is_empty(), "{s}");
    assert!(!r.connected_any());

    r.viewer
        .run(&["host", "add", "lab", "--bin", "~/bin/agent-swarm"]);
    let o = r.viewer.output(&[
        "host",
        "setup",
        "lab",
        "--bin",
        "~/other/agent-swarm",
        "--yes",
    ]);
    let s = out(&o);
    assert!(!o.status.success(), "{s}");
    assert_eq!(r.config().hosts["lab"].bin, "~/bin/agent-swarm", "{s}");
    assert!(!r.connected_any());
}

#[test]
fn an_unreachable_machine_stops_with_a_hint() {
    let r = rig();
    r.fake.set("unreachable", true);
    let o = r.viewer.output(&["host", "setup", "lab", "--yes"]);
    let s = out(&o);
    assert!(!o.status.success(), "{s}");
    assert!(s.contains("lab is unreachable"), "{s}");
    assert!(s.contains("Connection refused"), "{s}");
    assert!(s.contains("VPN"), "{s}");
    assert!(r.config().hosts.is_empty(), "{s}");
    assert!(!r.connected_any());
}

/// A probe that never answers is ended after `[ssh] connect_timeout_ms`
/// and leaves no ssh behind.
#[test]
fn a_probe_that_hangs_is_ended_by_the_connect_timeout() {
    let r = rig_with(|c| c.connect_timeout_ms = 1_000);
    r.fake.set("hang", true);
    let start = Instant::now();
    let o = r.viewer.output(&["host", "setup", "lab", "--yes"]);
    let took = start.elapsed();
    r.fake.set("hang", false);
    let s = out(&o);
    assert!(!o.status.success(), "{s}");
    assert!(s.contains("timed out after 1000 ms"), "{s}");
    assert!(took < secs(8), "{took:?}");
    assert!(r.config().hosts.is_empty(), "{s}");
    let marker = r.fake.binary.to_string_lossy().into_owned();
    wait_until("the hanging ssh to end", secs(5), || {
        processes_with(&marker).is_empty()
    });
}

/// The login works but opening the shared connection does not: the entry
/// is saved (the login step passed) and the setup fails; run again, it
/// finishes.
#[test]
fn a_refused_connection_keeps_the_entry_and_a_second_run_finishes() {
    let r = rig();
    r.fake.set("refuse", true);
    let o = r.viewer.output(&[
        "host",
        "setup",
        "lab",
        "--bin",
        "~/bin/agent-swarm",
        "--yes",
    ]);
    let s = out(&o);
    assert!(!o.status.success(), "{s}");
    assert!(s.contains("added [hosts.lab]"), "{s}");
    assert!(s.contains("login to lab failed (permission denied)"), "{s}");
    assert!(r.config().hosts.contains_key("lab"));

    r.fake.set("refuse", false);
    let o = r.viewer.output(&["host", "setup", "lab", "--yes"]);
    let s = out(&o);
    assert!(o.status.success(), "{s}");
    assert!(s.contains("is there already"), "{s}");
    r.disconnect("lab");
}

#[test]
fn at_a_terminal_the_host_key_is_accepted_and_the_key_put_there() {
    let r = rig();
    r.fake.set("unknown-hostkey", true);
    r.fake.set("refuse-key", true);
    let key = r.src_file("my.pub", &format!("{A_KEY}\n"));
    let t = r.in_terminal(&format!(
        "lab --bin '~/bin/agent-swarm' --key {} --yes",
        q(&key.to_string_lossy())
    ));
    let s = t.wait_for("RC=", secs(60));
    assert!(s.contains("RC=0"), "{s}");
    assert!(s.contains("host key is not known here yet"), "{s}");
    assert!(s.contains("key added"), "{s}");
    assert!(s.contains("lets you in with the key now"), "{s}");
    assert_eq!(
        std::fs::read_to_string(r.remote_home().join(".ssh/authorized_keys")).unwrap(),
        format!("{A_KEY}\n")
    );
    // the probes could ask nothing; the host key login authenticated
    // nothing (no password typed there, no session); the key copy asked
    let direct = r.fake.direct();
    let kinds: Vec<&str> = direct
        .iter()
        .map(|d| d.split(' ').next().unwrap_or(""))
        .collect();
    assert_eq!(kinds, ["yes", "hostkey", "yes", "ask", "yes"], "{direct:?}");
    assert_eq!(direct[1], "hostkey true", "{direct:?}");
    // their options come first (ssh keeps the first value): the host key
    // login asks and authenticates nothing; the key copy takes only the
    // host key known now; neither forwards anything
    let calls = r.fake.calls();
    let starting = |opts: &str| calls.iter().filter(|c| c.starts_with(opts)).count();
    assert_eq!(
        starting(
            "-o BatchMode=no -o StrictHostKeyChecking=ask -o PreferredAuthentications=none \
             -o ClearAllForwardings=yes -o ForwardAgent=no -o ForwardX11=no "
        ),
        1,
        "{calls:#?}"
    );
    assert_eq!(
        starting(
            "-o StrictHostKeyChecking=yes -o ClearAllForwardings=yes -o ForwardAgent=no \
             -o ForwardX11=no "
        ),
        1,
        "{calls:#?}"
    );
    r.disconnect("lab");
}

/// Settings that would take an unknown host key without showing it
/// (`StrictHostKeyChecking accept-new`, here in `[ssh] args`) do not count
/// for the probe: its `ask` comes first, and ssh keeps the first value.
/// The setup stops for a person to see the fingerprint.
#[test]
fn the_probe_takes_no_unknown_host_key_whatever_the_settings_say() {
    let r = rig_with(|c| {
        c.args = vec!["-o".into(), "StrictHostKeyChecking=accept-new".into()];
    });
    r.fake.set("unknown-hostkey", true);
    let o = r.viewer.output(&["host", "setup", "lab", "--yes"]);
    let s = out(&o);
    assert!(!o.status.success(), "{s}");
    assert!(s.contains("host key is not known here yet"), "{s}");
    assert!(!r.fake.dir.path().join("hostkey-accepted").exists(), "{s}");
    assert!(r.config().hosts.is_empty(), "{s}");
}

/// Settings that would log in past a changed host key
/// (`StrictHostKeyChecking no`) do not count either: the setup stops.
#[test]
fn a_changed_host_key_stops_also_when_the_settings_would_go_past_it() {
    let r = rig_with(|c| {
        c.args = vec!["-o".into(), "StrictHostKeyChecking=no".into()];
    });
    r.fake.set("changed-hostkey", true);
    let o = r.viewer.output(&["host", "setup", "lab", "--yes"]);
    let s = out(&o);
    assert!(!o.status.success(), "{s}");
    assert!(s.contains("is not the one known here"), "{s}");
    assert!(r.config().hosts.is_empty(), "{s}");
    assert!(!r.connected_any());
}

/// Declined at ssh's own question, the host key stays unknown: the setup
/// says so after one login that could ask, and does not ask again.
#[test]
fn a_host_key_declined_at_ssh_question_stops_after_one_try() {
    let r = rig();
    r.fake.set("unknown-hostkey", true);
    r.fake.set("hostkey-reject", true);
    let t = r.in_terminal("lab --yes");
    let s = t.wait_for("RC=", secs(30));
    assert!(s.contains("RC=1"), "{s}");
    assert!(s.contains("host key is still not known here"), "{s}");
    assert_eq!(s.matches("See its fingerprint now").count(), 1, "{s}");
    // what ssh said in that login is shown, marked as ssh's
    assert!(s.contains("ssh said:"), "{s}");
    assert!(s.contains("| Host key verification failed."), "{s}");
    let direct = r.fake.direct();
    assert_eq!(
        direct.iter().filter(|d| d.starts_with("hostkey ")).count(),
        1,
        "{direct:?}"
    );
    assert!(!direct.iter().any(|d| d.starts_with("ask ")), "{direct:?}");
    assert!(r.config().hosts.is_empty(), "{s}");
}

/// Declining the key copy goes on with a password at every connect.
#[test]
fn declining_the_key_copy_goes_on_with_the_password() {
    let r = rig();
    r.fake.set("refuse-key", true);
    let t = r.in_terminal("lab --ssh lab --bin '~/bin/agent-swarm'");
    t.wait_for("Put your public key there now", secs(20));
    t.keys(&["n", "Enter"], false);
    t.wait_for("Which of its groups", secs(30));
    t.keys(&["Enter"], false);
    t.wait_for("Connect to it whenever the TUI starts", secs(20));
    t.keys(&["Enter"], false);
    let s = t.wait_for("RC=", secs(30));
    assert!(s.contains("RC=0"), "{s}");
    assert!(s.contains("every connect asks for the password"), "{s}");
    assert!(!r.remote_home().join(".ssh/authorized_keys").exists());
    r.disconnect("lab");
}

/// A key that is there but still cannot log in without asking (a
/// passphrase no agent holds, a second factor) is said, and the setup goes
/// on: the connect may ask.
#[test]
fn a_key_that_still_asks_is_noted_and_the_setup_goes_on() {
    let r = rig();
    r.fake.set("refuse-batch", true);
    let key = r.src_file("my.pub", &format!("{A_KEY}\n"));
    let t = r.in_terminal(&format!(
        "lab --bin '~/bin/agent-swarm' --key {} --yes",
        q(&key.to_string_lossy())
    ));
    let s = t.wait_for("RC=", secs(60));
    assert!(s.contains("RC=0"), "{s}");
    assert!(s.contains("key added"), "{s}");
    assert!(
        s.contains("the key is there, but a login that may ask nothing still fails"),
        "{s}"
    );
    r.disconnect("lab");
}

/// A key copy that fails there stops the setup: nothing saved.
#[test]
fn a_failed_key_copy_stops_before_anything_is_saved() {
    let r = rig();
    r.fake.set("refuse-key", true);
    // `~/.ssh` there is a file: the directory cannot be made
    std::fs::write(r.remote_home().join(".ssh"), "not a directory").unwrap();
    let key = r.src_file("my.pub", &format!("{A_KEY}\n"));
    let t = r.in_terminal(&format!("lab --key {} --yes", q(&key.to_string_lossy())));
    let s = t.wait_for("RC=", secs(60));
    assert!(s.contains("RC=1"), "{s}");
    assert!(s.contains("putting the key there failed"), "{s}");
    // the line itself to add, not a file name (which could be a private
    // key's)
    assert!(
        s.contains("append this line to ~/.ssh/authorized_keys on lab:"),
        "{s}"
    );
    assert!(s.contains(&format!("  {A_KEY}")), "{s}");
    assert!(r.config().hosts.is_empty(), "{s}");
    assert_eq!(
        std::fs::read_to_string(r.remote_home().join(".ssh")).unwrap(),
        "not a directory"
    );
}

// ---------------------------------------------------------------------------
// Which key

/// A private key given as `--key` is refused before any login that could
/// send it: it never leaves this machine.
#[test]
fn a_private_key_given_as_key_is_never_sent() {
    let r = rig();
    r.fake.set("refuse-key", true);
    for (name, text, says) in [
        (
            "id_ed25519",
            "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjEAAAAA\n\
             -----END OPENSSH PRIVATE KEY-----\n",
            "exactly one line",
        ),
        (
            "one_line",
            "-----BEGIN OPENSSH PRIVATE KEY----- b3BlbnNzaC1rZXktdjEAAAAA",
            "it is a private key",
        ),
    ] {
        let key = r.src_file(name, text);
        let t = r.in_terminal(&format!("lab --key {} --yes", q(&key.to_string_lossy())));
        let s = t.wait_for("RC=", secs(30));
        assert!(s.contains("RC=1"), "{s}");
        assert!(s.contains(says), "{s}");
        assert!(!r.remote_home().join(".ssh/authorized_keys").exists());
    }
    // the probes only: no login that could ask, so nothing was sent
    let direct = r.fake.direct();
    assert!(direct.iter().all(|d| d.starts_with("yes ")), "{direct:?}");
    assert!(r.config().hosts.is_empty());
}

/// Without `--key`, a `.pub` in the (private) `~/.ssh` is used.
#[test]
fn a_public_key_in_the_ssh_directory_is_used() {
    let live = LiveGuard::new();
    let r = rig();
    r.fake.set("refuse-key", true);
    let ssh = r.viewer_home().join(".ssh");
    std::fs::create_dir_all(&ssh).unwrap();
    std::fs::write(
        ssh.join("id_ecdsa.pub"),
        "ecdsa-sha2-nistp256 AAAAE2 me@viewer\n",
    )
    .unwrap();
    // its private key (only its name counts here)
    std::fs::write(ssh.join("id_ecdsa"), "private\n").unwrap();
    let t = r.in_terminal("lab --bin '~/bin/agent-swarm' --yes");
    let s = t.wait_for("RC=", secs(60));
    assert!(s.contains("RC=0"), "{s}");
    assert!(
        s.contains("id_ecdsa.pub into ~/.ssh/authorized_keys"),
        "{s}"
    );
    assert_eq!(
        std::fs::read_to_string(r.remote_home().join(".ssh/authorized_keys")).unwrap(),
        "ecdsa-sha2-nistp256 AAAAE2 me@viewer\n"
    );
    r.disconnect("lab");
    live.check();
}

/// A `.pub` without its private key (in an agent, on a security key, or
/// deleted) is put there only when the person says so: the default is no.
/// Said no, a key is offered to be made, never over that `.pub`.
#[test]
fn a_pub_without_its_private_key_is_used_only_when_asked() {
    let live = LiveGuard::new();
    let r = rig();
    r.fake.set("refuse-key", true);
    let ssh = r.viewer_home().join(".ssh");
    std::fs::create_dir_all(&ssh).unwrap();
    let lone = "ssh-ed25519 AAAAC3Lone me@old\n";
    std::fs::write(ssh.join("id_ed25519.pub"), lone).unwrap();

    // `--yes` takes the default, no; making a key would need a file name
    // that is taken: the setup stops, nothing was put there
    let t = r.in_terminal("lab --bin '~/bin/agent-swarm' --yes");
    let s = t.wait_for("RC=", secs(60));
    assert!(s.contains("RC=1"), "{s}");
    assert!(s.contains("has no private key next to it"), "{s}");
    assert!(s.contains("there anyway? [y/N] (--yes)"), "{s}");
    assert!(
        s.contains("is there already, without the rest of a key pair"),
        "{s}"
    );
    assert!(!r.remote_home().join(".ssh/authorized_keys").exists());
    assert_eq!(
        std::fs::read_to_string(ssh.join("id_ed25519.pub")).unwrap(),
        lone
    );
    assert!(!ssh.join("id_ed25519").exists());
    assert!(r.config().hosts.is_empty(), "{s}");

    // said yes: it is put there
    let t = r.in_terminal("lab --ssh lab --bin '~/bin/agent-swarm'");
    t.wait_for("Put your public key there now", secs(30));
    t.keys(&["Enter"], false);
    t.wait_for("there anyway? [y/N]", secs(20));
    t.keys(&["y", "Enter"], false);
    t.wait_for("Which of its groups", secs(30));
    t.keys(&["Enter"], false);
    t.wait_for("Connect to it whenever the TUI starts", secs(20));
    t.keys(&["Enter"], false);
    let s = t.wait_for("RC=", secs(60));
    assert!(s.contains("RC=0"), "{s}");
    assert_eq!(
        std::fs::read_to_string(r.remote_home().join(".ssh/authorized_keys")).unwrap(),
        lone
    );
    r.disconnect("lab");
    live.check();
}

/// A private key without its `.pub` is read (`ssh-keygen -y`), never made
/// anew over it: the key itself stays as it was, and no file is written.
#[test]
fn a_private_key_without_its_pub_is_read_not_replaced() {
    let Some(keygen) = ssh_keygen() else {
        return;
    };
    let live = LiveGuard::new();
    let r = rig();
    r.fake.set("refuse-key", true);
    let home = r.viewer_home();
    let private = home.join(".ssh/id_ed25519");
    make_key(&keygen, &home, &private);
    let public = std::fs::read_to_string(home.join(".ssh/id_ed25519.pub")).unwrap();
    std::fs::remove_file(home.join(".ssh/id_ed25519.pub")).unwrap();
    let before = std::fs::read(&private).unwrap();
    let t = r.in_terminal("lab --bin '~/bin/agent-swarm' --yes");
    let s = t.wait_for("RC=", secs(60));
    assert!(s.contains("RC=0"), "{s}");
    assert!(s.contains("has no .pub file next to it"), "{s}");
    assert!(!s.contains("You have no SSH key yet"), "{s}");
    assert_eq!(std::fs::read(&private).unwrap(), before);
    assert!(!home.join(".ssh/id_ed25519.pub").exists());
    let there = std::fs::read_to_string(r.remote_home().join(".ssh/authorized_keys")).unwrap();
    assert_eq!(key_body(&there), key_body(&public), "{there}");
    r.disconnect("lab");
    live.check();
}

/// Without any key one is made: `~/.ssh` first (0700), then `ssh-keygen`,
/// which asks for a passphrase on the terminal.
#[test]
fn without_any_key_one_is_made() {
    let Some(_keygen) = ssh_keygen() else {
        return;
    };
    let live = LiveGuard::new();
    let r = rig();
    r.fake.set("refuse-key", true);
    let home = r.viewer_home();
    assert!(!home.join(".ssh").exists());
    let t = r.in_terminal("lab --bin '~/bin/agent-swarm' --yes");
    t.wait_for("Enter passphrase", secs(30));
    t.keys(&["Enter"], false);
    t.wait_for("Enter same passphrase", secs(10));
    t.keys(&["Enter"], false);
    let s = t.wait_for("RC=", secs(60));
    assert!(s.contains("RC=0"), "{s}");
    assert!(s.contains("You have no SSH key yet"), "{s}");
    let ssh = home.join(".ssh");
    assert_eq!(
        std::fs::metadata(&ssh).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert!(ssh.join("id_ed25519").is_file());
    assert_eq!(
        std::fs::metadata(ssh.join("id_ed25519"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    let public = std::fs::read_to_string(ssh.join("id_ed25519.pub")).unwrap();
    assert_eq!(
        std::fs::read_to_string(r.remote_home().join(".ssh/authorized_keys")).unwrap(),
        public
    );
    // the directory it was made in is gone
    assert_eq!(names_in(&ssh), ["id_ed25519", "id_ed25519.pub"]);
    r.disconnect("lab");
    live.check();
}

/// A key file that appears while `ssh-keygen` asks (another setup, a sync)
/// is never written over: the new key is not used, and its private half is
/// taken back, so no half pair is left.
#[test]
fn a_key_file_that_appears_meanwhile_is_not_replaced() {
    let Some(_keygen) = ssh_keygen() else {
        return;
    };
    let live = LiveGuard::new();
    let r = rig();
    r.fake.set("refuse-key", true);
    let ssh = r.viewer_home().join(".ssh");
    let t = r.in_terminal("lab --bin '~/bin/agent-swarm' --yes");
    t.wait_for("Enter passphrase", secs(30));
    std::fs::write(ssh.join("id_ed25519.pub"), "theirs\n").unwrap();
    t.keys(&["Enter"], false);
    t.wait_for("Enter same passphrase", secs(10));
    t.keys(&["Enter"], false);
    let s = t.wait_for("RC=", secs(60));
    assert!(s.contains("RC=1"), "{s}");
    assert!(s.contains("appeared while the key was made"), "{s}");
    assert_eq!(
        std::fs::read_to_string(ssh.join("id_ed25519.pub")).unwrap(),
        "theirs\n"
    );
    assert_eq!(names_in(&ssh), ["id_ed25519.pub"]);
    assert!(!r.remote_home().join(".ssh/authorized_keys").exists());
    live.check();
}

/// The names in `dir`, sorted.
fn names_in(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

// ---------------------------------------------------------------------------
// What is there

#[test]
fn agent_swarm_found_elsewhere_there_is_used() {
    let r = rig();
    // the shell there does not find it by name, but it is in ~/.local/bin;
    // a greeting of the login shell comes before its `version` answer
    remote_wrapper(&r.remote, &r.remote_home().join(".local/bin/agent-swarm"));
    r.private_path(&[]);
    r.fake.set("noise", true);
    let o = r.viewer.output(&["host", "setup", "lab", "--yes"]);
    let s = out(&o);
    assert!(o.status.success(), "{s}");
    assert!(s.contains("no agent-swarm at agent-swarm there"), "{s}");
    assert!(
        s.contains("set [hosts.lab] bin = \"~/.local/bin/agent-swarm\""),
        "{s}"
    );
    assert_eq!(r.config().hosts["lab"].bin, "~/.local/bin/agent-swarm");
    assert_eq!(r.sends(), 0);
    r.disconnect("lab");
}

/// What is found elsewhere is offered only when it answers `version` as
/// agent-swarm; the install then does not replace it either.
#[test]
fn a_program_found_elsewhere_that_is_not_agent_swarm_is_not_used() {
    let r = rig();
    let other = r.remote_home().join(".local/bin/agent-swarm");
    write_plain(
        &other,
        "[ \"$1\" = --probe ] && exit 0\necho other-tool 1.0\n",
    );
    let before = std::fs::read(&other).unwrap();
    r.private_path(&[]);
    let o = r.viewer.output(&["host", "setup", "lab", "--yes"]);
    let s = out(&o);
    assert!(!o.status.success(), "{s}");
    assert!(
        s.contains("~/.local/bin/agent-swarm there does not answer as agent-swarm; not used"),
        "{s}"
    );
    assert!(!s.contains("Use the one at"), "{s}");
    assert!(
        s.contains("does not answer `version` as agent-swarm (it answered as another program)"),
        "{s}"
    );
    assert_eq!(r.config().hosts["lab"].bin, "agent-swarm");
    assert_eq!(std::fs::read(&other).unwrap(), before);
    assert_eq!(r.sends(), 0, "{s}");
    r.disconnect("lab");
}

/// A machine without agent-swarm gets it (`--from`, here a copy of the
/// remote installation's wrapper), once; its shell does not find it by
/// name, so `bin` is set to where it went. A greeting of the login shell
/// changes nothing.
#[test]
fn a_fresh_machine_without_agent_swarm_gets_it_installed() {
    let live = LiveGuard::new();
    let r = rig();
    r.private_path(&[]);
    r.fake.set("noise", true);
    let from = r.src.path().join("agent-swarm");
    remote_wrapper(&r.remote, &from);
    let o = r.viewer.output(&[
        "host",
        "setup",
        "lab",
        "--from",
        &from.to_string_lossy(),
        "--yes",
    ]);
    let s = out(&o);
    assert!(o.status.success(), "{s}");
    for want in [
        "no agent-swarm at agent-swarm there",
        "Install it there now? [Y/n] (--yes)",
        "lab: installed agent-swarm 0.1.0 at ~/.local/bin/agent-swarm (nothing was there before)",
        "agent-swarm 0.1.0 answers there",
        "lab is set up. Next:",
    ] {
        assert!(s.contains(want), "missing {want:?}:\n{s}");
    }
    assert_eq!(r.sends(), 1, "{s}");
    assert_eq!(r.config().hosts["lab"].bin, "~/.local/bin/agent-swarm");
    assert_eq!(
        std::fs::read(r.remote_home().join(".local/bin/agent-swarm")).unwrap(),
        std::fs::read(&from).unwrap()
    );
    r.disconnect("lab");
    live.check();
}

/// An older agent-swarm there is replaced (the default), once: what was
/// installed answers in another version than this one (`--from` a build
/// of its own), and that is not taken for a reason to install again.
#[test]
fn an_older_agent_swarm_there_is_replaced_once() {
    let r = rig();
    write_plain(
        &r.remote_home().join("old/agent-swarm"),
        &pretend(&r, "0.0.8"),
    );
    let from = r.src_file("agent-swarm-0.0.9", &pretend(&r, "0.0.9"));
    let o = r.viewer.output(&[
        "host",
        "setup",
        "lab",
        "--bin",
        "~/old/agent-swarm",
        "--from",
        &from.to_string_lossy(),
        "--yes",
    ]);
    let s = out(&o);
    assert!(o.status.success(), "{s}");
    assert!(s.contains("it runs agent-swarm 0.0.8"), "{s}");
    // the question names the file that would go there
    assert_eq!(
        s.matches(&format!("Replace it with {}? [Y/n]", from.display()))
            .count(),
        1,
        "{s}"
    );
    assert!(
        s.contains("lab: installed agent-swarm 0.0.9 at ~/old/agent-swarm (was 0.0.8)"),
        "{s}"
    );
    assert!(s.contains("agent-swarm 0.0.9 answers there"), "{s}");
    assert!(!s.contains("still does not answer"), "{s}");
    assert_eq!(r.sends(), 1, "{s}");
    r.disconnect("lab");
}

/// `--from` an older build than the one there: tried (the setup cannot
/// know its version before it answered there), and not put over the newer
/// one when the answer was only the default (`--yes`). The file there is
/// unchanged and the new one is removed.
#[test]
fn an_older_from_build_is_not_put_over_a_newer_one() {
    let r = rig();
    let there = r.remote_home().join("old/agent-swarm");
    write_plain(&there, &pretend(&r, "0.0.9"));
    let before = std::fs::read(&there).unwrap();
    let from = r.src_file("agent-swarm-0.0.8", &pretend(&r, "0.0.8"));
    let o = r.viewer.output(&[
        "host",
        "setup",
        "lab",
        "--bin",
        "~/old/agent-swarm",
        "--from",
        &from.to_string_lossy(),
        "--yes",
    ]);
    let s = out(&o);
    assert!(!o.status.success(), "{s}");
    assert!(
        s.contains("is agent-swarm 0.0.8, older than the 0.0.9 there, and is not put over it"),
        "{s}"
    );
    assert!(s.contains("the old file is unchanged"), "{s}");
    assert!(s.contains("was removed"), "{s}");
    assert_eq!(std::fs::read(&there).unwrap(), before);
    assert_eq!(names_in(&r.remote_home().join("old")), ["agent-swarm"]);
    assert_eq!(r.sends(), 1, "{s}");
    r.disconnect("lab");
}

/// A file at `bin` that is not agent-swarm is never replaced by the
/// setup, also when it looks like an older one (it does not know `api`):
/// it does not answer `version` as agent-swarm, so nothing is sent.
#[test]
fn a_file_there_that_is_not_agent_swarm_is_left_alone() {
    let r = rig();
    let there = r.remote_home().join("tools/agent-swarm");
    write_plain(
        &there,
        "[ \"$1\" = --probe ] && exit 0\n\
         if [ \"$1\" = api ]; then echo \"error: unrecognized subcommand 'api'\" >&2; exit 2; fi\n\
         echo other-tool 1.0\n",
    );
    let before = std::fs::read(&there).unwrap();
    let o = r.viewer.output(&[
        "host",
        "setup",
        "lab",
        "--bin",
        "~/tools/agent-swarm",
        "--yes",
    ]);
    let s = out(&o);
    assert!(!o.status.success(), "{s}");
    assert!(
        s.contains("Replace it with this version? [Y/n] (--yes)"),
        "{s}"
    );
    assert!(
        s.contains(
            "~/tools/agent-swarm there does not answer `version` as agent-swarm (it answered as \
             another program)"
        ),
        "{s}"
    );
    assert!(s.contains("nothing was sent and it is unchanged"), "{s}");
    assert_eq!(std::fs::read(&there).unwrap(), before);
    assert_eq!(r.sends(), 0, "{s}");
    r.disconnect("lab");
}

/// A newer agent-swarm there is kept unless the person says otherwise:
/// `--yes` does not replace it.
#[test]
fn a_newer_agent_swarm_there_is_kept() {
    let r = rig();
    let there = r.remote_home().join("new/agent-swarm");
    write_plain(&there, &pretend(&r, "9.9.9"));
    let before = std::fs::read(&there).unwrap();
    let o = r.viewer.output(&[
        "host",
        "setup",
        "lab",
        "--bin",
        "~/new/agent-swarm",
        "--yes",
    ]);
    let s = out(&o);
    assert!(o.status.success(), "{s}");
    assert!(s.contains("it runs agent-swarm 9.9.9"), "{s}");
    assert!(s.contains("it is not older than this one"), "{s}");
    assert!(
        s.contains("Replace it with this version? [y/N] (--yes)"),
        "{s}"
    );
    assert!(s.contains("agent-swarm 9.9.9 answers there"), "{s}");
    assert_eq!(r.sends(), 0, "{s}");
    assert_eq!(std::fs::read(&there).unwrap(), before);
    r.disconnect("lab");
}

/// An install that fails is listed at the end, with its reason, and the
/// setup fails.
#[test]
fn a_failed_install_is_listed_and_the_setup_fails() {
    let r = rig();
    r.private_path(&[]);
    let missing = r.src.path().join("missing/agent-swarm");
    let o = r.viewer.output(&[
        "host",
        "setup",
        "lab",
        "--from",
        &missing.to_string_lossy(),
        "--yes",
    ]);
    let s = out(&o);
    assert_eq!(o.status.code(), Some(1), "{s}");
    assert!(s.contains("lab is not fully set up:"), "{s}");
    assert!(
        s.contains("- installing agent-swarm on lab failed:")
            && s.contains("no such file or directory"),
        "{s}"
    );
    assert!(s.contains("it has no sessions or groups yet"), "{s}");
    assert_eq!(r.sends(), 0, "{s}");
    r.disconnect("lab");
}

/// Declining the install at a terminal: the setup goes on to the end and
/// lists it.
#[test]
fn declining_the_install_at_a_terminal_lists_it() {
    let r = rig();
    r.private_path(&[]);
    let t = r.in_terminal("lab --ssh lab");
    t.wait_for("Install it there now?", secs(30));
    t.keys(&["n", "Enter"], false);
    t.wait_for("Which of its groups", secs(20));
    t.keys(&["Enter"], false);
    t.wait_for("Connect to it whenever the TUI starts", secs(20));
    t.keys(&["Enter"], false);
    let s = t.wait_for("RC=", secs(30));
    assert!(s.contains("RC=1"), "{s}");
    assert!(s.contains("lab is not fully set up:"), "{s}");
    assert!(s.contains("- agent-swarm is not installed on lab"), "{s}");
    assert_eq!(r.sends(), 0);
    r.disconnect("lab");
}

/// No tmux on the `PATH` of commands over ssh is a problem; the rest is
/// still done.
#[test]
fn no_tmux_there_is_a_problem() {
    let r = rig();
    // `sh` and `uname` for the check, and what the fake `ssh` itself runs
    // after it set this `PATH` (`rm`, `mkfifo`, `cat`); no tmux
    let bin = r.remote.root.path().join("sysbin");
    std::fs::create_dir_all(&bin).unwrap();
    for name in ["sh", "uname", "rm", "mkfifo", "cat"] {
        let to = ["/usr/bin", "/bin"]
            .iter()
            .map(|d| Path::new(d).join(name))
            .find(|p| p.exists())
            .unwrap_or_else(|| panic!("no {name}"));
        std::os::unix::fs::symlink(to, bin.join(name)).unwrap();
    }
    assert!(!bin.join("tmux").exists());
    r.fake.set_remote_path(Some(&bin.to_string_lossy()));
    let o = r.viewer.output(&[
        "host",
        "setup",
        "lab",
        "--bin",
        "~/bin/agent-swarm",
        "--yes",
    ]);
    let s = out(&o);
    assert_eq!(o.status.code(), Some(1), "{}: {s}", o.status);
    assert!(s.contains("- no tmux on lab's PATH"), "{s}");
    assert!(s.contains("agent-swarm 0.1.0 answers there"), "{s}");
    assert!(s.contains("showing all"), "{s}");
    r.disconnect("lab");
}

#[test]
fn at_a_terminal_the_answers_are_asked() {
    let r = rig();
    let t = r.in_terminal("--bin '~/bin/agent-swarm'");
    t.wait_for("Name for this machine here", secs(20));
    t.keys(&["box1", "Enter"], false);
    t.wait_for("SSH destination", secs(20));
    t.keys(&["Enter"], false);
    t.wait_for("Which of its groups", secs(30));
    let s = t.screen();
    assert!(s.contains("work  2 sessions"), "{s}");
    t.keys(&["work, -", "Enter"], false);
    t.wait_for("Connect to it whenever the TUI starts", secs(20));
    t.keys(&["maybe", "Enter"], false);
    t.wait_for("answer y or n", secs(20));
    t.keys(&["y", "Enter"], false);
    let s = t.wait_for("RC=", secs(30));
    assert!(s.contains("RC=0"), "{s}");
    let cfg = r.config();
    let h = &cfg.hosts["box1"];
    assert_eq!(h.ssh, None);
    assert_eq!(
        h.groups,
        Some(HostGroups::List(vec!["work".into(), String::new()]))
    );
    assert_eq!(h.connect, ConnectMode::Auto);
    r.disconnect("box1");
}
