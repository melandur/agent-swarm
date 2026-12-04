//! Upkeep of other machines (`docs/multi-machine.md` section 8.3): `host
//! install` / `host update`, the version shown by `host list` and `host
//! check`, and `doctor`'s section on machines; over the fake `ssh` and
//! the private OpenSSH server (`tests/common/ssh.rs`).
//!
//! **The installed agent-swarm of this machine must survive these tests.**
//! The fake ssh gives the remote command a private `HOME`; every test that
//! lets the remote shell look a name up gives it a `PATH` without the real
//! home ([`FakeSsh::set_remote_path`]) and checks that what was written is
//! inside the test's directory. With the private server the remote session
//! is this machine with the real `HOME` and `PATH`: there `bin` is always a
//! full path in a private directory. [`LiveGuard`] checks that the real
//! `~/.local/bin/agent-swarm` was not changed.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;
#[path = "common/ssh.rs"]
mod ssh_fixture;

use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Instant;

use common::{Env, secs};
use serde_json::Value;
use ssh_fixture::{FakeSsh, ShortDir, SshServer, remote_wrapper, ssh_toml, write_script};

/// The real `~/.local/bin/agent-swarm` (and wherever a shell finds
/// `agent-swarm`): size, mtime and inode before the test, compared by
/// [`LiveGuard::check`].
struct LiveGuard {
    files: Vec<(PathBuf, Option<Stamp>)>,
}

/// Size, mtime (seconds, nanoseconds) and inode of a file.
type Stamp = (u64, i64, i64, u64);

impl LiveGuard {
    fn new() -> LiveGuard {
        let mut paths: Vec<PathBuf> = Vec::new();
        if let Some(h) = std::env::var_os("HOME") {
            paths.push(PathBuf::from(h).join(".local/bin/agent-swarm"));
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
                let m = std::fs::metadata(&p)
                    .ok()
                    .map(|m| (m.len(), m.mtime(), m.mtime_nsec(), m.ino()));
                (p, m)
            })
            .collect();
        LiveGuard { files }
    }

    fn check(&self) {
        for (p, before) in &self.files {
            let now = std::fs::metadata(p)
                .ok()
                .map(|m| (m.len(), m.mtime(), m.mtime_nsec(), m.ino()));
            assert_eq!(&now, before, "{} changed during the test", p.display());
        }
    }
}

/// An agent-swarm stand-in: answers `version` and `version --json` with
/// `version`; anything else fails. It has no `#!` line (`host install`
/// refuses to replace a script that starts with one: a wrapper); the shell
/// runs a file without one as a shell script.
fn stand_in(version: &str) -> String {
    format!(
        "# agent-swarm stand-in\n[ \"$1\" = \"--probe\" ] && exit 0\n\
         if [ \"$1\" = version ]; then\n\
         if [ \"$2\" = --json ]; then printf '{{\\n  \"name\": \"agent-swarm\",\\n  \"version\": \"%s\"\\n}}\\n' {version}; \
         else echo \"agent-swarm {version}\"; fi\nexit 0\nfi\n\
         echo \"stand-in {version}: $*\" >&2\nexit 3\n"
    )
}

/// Write a stand-in where it will be run (probed until it can run).
fn put_stand_in(path: &Path, version: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    write_plain(path, &stand_in(version));
}

/// Write an executable file without a `#!` line and wait until `sh` can
/// run it (ETXTBSY while another test thread forks): it must answer
/// `--probe`. ([`write_script`] executes it directly, which needs `#!`.)
fn write_plain(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    for _ in 0..200 {
        let o = std::process::Command::new("/bin/sh")
            .args(["-c", "\"$0\" --probe"])
            .arg(path)
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        if o.status.success() {
            return;
        }
        assert!(
            err(&o).contains("busy"),
            "probe of {} failed: {o:?}",
            path.display()
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("could not execute {}", path.display());
}

/// `~/<dir>/agent-swarm`: the remote installation's agent-swarm, but it
/// says it is `version` (in `version --json` and in `api snapshot`).
fn pretend_version(r: &Rig, dir: &str, version: &str) {
    let real = r.home().join("bin/agent-swarm");
    let path = r.home().join(dir).join("agent-swarm");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    write_script(
        &path,
        &format!(
            "#!/bin/sh\n[ \"$1\" = \"--probe\" ] && exit 0\n\
             {} \"$@\" | sed 's/\"version\": *\"{}\"/\"version\":\"{version}\"/'\n",
            ssh_fixture::q(&real.to_string_lossy()),
            env!("CARGO_PKG_VERSION")
        ),
    );
}

/// A local file to send (`--from`).
fn source(dir: &Path, name: &str, text: &str) -> PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, text).unwrap();
    p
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

fn json_of(o: &Output) -> Value {
    serde_json::from_slice(&o.stdout).unwrap_or_else(|e| panic!("bad JSON: {e}\n{}", out(o)))
}

fn mode_of(p: &Path) -> u32 {
    std::fs::metadata(p).unwrap().permissions().mode() & 0o777
}

/// The entries of `dir` named `*.agent-swarm-new*` (the temporary files
/// of an install).
fn leftovers(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .map(|r| {
            r.filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .is_some_and(|n| n.to_string_lossy().contains(".agent-swarm-new"))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The fake: a remote installation, its home, and a viewer whose config
/// has `hosts`.
struct Rig {
    remote: Env,
    fake: FakeSsh,
    viewer: Env,
    _rt: ShortDir,
    src: tempfile::TempDir,
}

fn rig(hosts: &str) -> Rig {
    rig_with_timeout(hosts, 10_000)
}

/// [`rig`] with `[ssh] command_timeout_ms`.
fn rig_with_timeout(hosts: &str, command_timeout_ms: u64) -> Rig {
    let remote = Env::new();
    let fake = FakeSsh::new(&remote);
    let rt = ShortDir::new();
    let mut viewer = Env::with_config(&format!(
        "{}{hosts}",
        ssh_toml(&fake.ssh_config(command_timeout_ms))
    ));
    viewer.runtime = rt.path().to_path_buf();
    Rig {
        remote,
        fake,
        viewer,
        _rt: rt,
        src: tempfile::tempdir().unwrap(),
    }
}

impl Rig {
    fn home(&self) -> PathBuf {
        self.remote.root.path().join("home")
    }

    fn config_text(&self) -> String {
        std::fs::read_to_string(self.viewer.paths().config_file()).unwrap()
    }

    /// Calls that sent a file.
    fn sends(&self) -> usize {
        self.fake
            .calls()
            .iter()
            .filter(|c| c.contains("cat >"))
            .count()
    }

    fn connect(&self, name: &str) {
        code(&self.viewer, &["host", "connect", name, "--no-hold"], 0);
    }

    /// A remote `PATH` without anything of the real home: `dirs` (inside
    /// the test's directories), then the system's.
    fn private_path(&self, dirs: &[&Path]) {
        let mut parts: Vec<String> = dirs
            .iter()
            .map(|d| {
                assert!(d.starts_with(self.remote.root.path()), "{}", d.display());
                d.to_string_lossy().into_owned()
            })
            .collect();
        parts.extend(["/usr/bin".to_string(), "/bin".to_string()]);
        for sys in ["/usr/bin/agent-swarm", "/bin/agent-swarm"] {
            assert!(
                !Path::new(sys).exists(),
                "{sys} exists: these tests would look agent-swarm up there"
            );
        }
        self.fake.set_remote_path(Some(&parts.join(":")));
    }
}

#[test]
fn install_by_path_reports_replaces_and_skips_the_same_file() {
    let live = LiveGuard::new();
    let r = rig("[hosts.nugget]\nbin = \"~/inst/agent-swarm\"\n");
    let v = &r.viewer;
    let target = r.home().join("inst/agent-swarm");
    let v1 = source(r.src.path(), "v1", &stand_in("1.0.0"));
    let v1s = v1.to_string_lossy().into_owned();

    // not connected, no terminal: no login, nothing sent
    let o = code(v, &["host", "install", "nugget", "--from", &v1s], 1);
    assert!(
        out(&o).contains("nugget: failed: not connected to nugget"),
        "{}",
        out(&o)
    );
    assert!(r.fake.calls().is_empty(), "{:?}", r.fake.calls());
    r.connect("nugget");

    // a configured path whose directory is missing: not created, a failure
    let o = code(v, &["host", "install", "nugget", "--from", &v1s], 1);
    assert!(
        out(&o).contains("nugget: failed: writing the new file failed there"),
        "{}",
        out(&o)
    );
    assert!(!r.home().join("inst").exists());

    std::fs::create_dir(r.home().join("inst")).unwrap();
    let o = code(v, &["host", "install", "nugget", "--from", &v1s], 0);
    assert_eq!(
        out(&o),
        "nugget: installed agent-swarm 1.0.0 at ~/inst/agent-swarm (nothing was there before)\n"
    );
    assert_eq!(std::fs::read(&target).unwrap(), std::fs::read(&v1).unwrap());
    assert_eq!(mode_of(&target), 0o755);
    assert!(leftovers(&r.home().join("inst")).is_empty());

    // the same file again: nothing sent
    let sends = r.sends();
    let o = code(v, &["host", "install", "nugget", "--from", &v1s], 0);
    assert_eq!(
        out(&o),
        "nugget: already the same file at ~/inst/agent-swarm (agent-swarm 1.0.0); nothing sent\n"
    );
    assert_eq!(r.sends(), sends);

    // a new one replaces it
    let v2 = source(r.src.path(), "v2", &stand_in("2.0.0"));
    let o = code(
        v,
        &[
            "--json",
            "host",
            "install",
            "nugget",
            "--from",
            &v2.to_string_lossy(),
        ],
        0,
    );
    let j = &json_of(&o)[0];
    assert_eq!(j["outcome"], "installed", "{j:#}");
    assert_eq!(j["version"], "2.0.0");
    assert_eq!(j["previous_version"], "1.0.0");
    assert_eq!(j["replaced"], true);
    assert_eq!(j["path"], "~/inst/agent-swarm");
    assert_eq!(j["placed"], "configured");
    assert_eq!(j["bytes"], std::fs::metadata(&v2).unwrap().len());
    assert_eq!(j["bin_set"], Value::Null);
    assert_eq!(j["ok"], true);
    assert_eq!(std::fs::read(&target).unwrap(), std::fs::read(&v2).unwrap());

    // a file there that is no agent-swarm is replaced, and said so
    // (ETXTBSY would make it print nothing: wait until it runs)
    write_plain(
        &target,
        "[ \"$1\" = \"--probe\" ] && exit 0\necho not a program\n",
    );
    let o = code(v, &["host", "install", "nugget", "--from", &v1s], 0);
    assert!(
        out(&o).contains("(replaced a file that did not answer as agent-swarm)"),
        "{}",
        out(&o)
    );
    // a directory in its place: refused
    std::fs::remove_file(&target).unwrap();
    std::fs::create_dir(&target).unwrap();
    let o = code(v, &["host", "install", "nugget", "--from", &v1s], 1);
    assert!(out(&o).contains("is not a regular file"), "{}", out(&o));
    std::fs::remove_dir(&target).unwrap();

    // an absolute path; an unknown host
    let abs = r.home().join("abs/agent-swarm");
    std::fs::create_dir_all(abs.parent().unwrap()).unwrap();
    let cfg = r.config_text() + &format!("[hosts.abs]\nbin = {:?}\n", abs.to_string_lossy());
    std::fs::write(r.viewer.paths().config_file(), cfg).unwrap();
    r.connect("abs");
    let o = code(v, &["host", "install", "abs", "--from", &v1s], 0);
    // (shown as ~/… under that machine's home)
    assert!(
        out(&o).contains("at ~/abs/agent-swarm (nothing"),
        "{}",
        out(&o)
    );
    assert_eq!(std::fs::read(&abs).unwrap(), std::fs::read(&v1).unwrap());
    let e = err(&code(v, &["host", "install", "ghost"], 1));
    assert!(e.contains("no host named 'ghost'"), "{e}");
    code(v, &["host", "install"], 2);
    live.check();
}

#[test]
fn install_chooses_the_file_for_the_machine() {
    let live = LiveGuard::new();
    let r = rig("[hosts.nugget]\nbin = \"~/inst/agent-swarm\"\n");
    let v = &r.viewer;
    std::fs::create_dir(r.home().join("inst")).unwrap();
    let target = r.home().join("inst/agent-swarm");
    r.connect("nugget");
    // (the fake runs the remote command here: the same kind of machine)
    let this = format!("agent-swarm-{}-unknown-linux-musl", std::env::consts::ARCH);
    let other = if std::env::consts::ARCH == "aarch64" {
        "agent-swarm-x86_64-unknown-linux-musl"
    } else {
        "agent-swarm-aarch64-unknown-linux-musl"
    };

    // a directory: the release file for that machine
    let rel = r.src.path().join("release");
    std::fs::create_dir(&rel).unwrap();
    source(&rel, other, &stand_in("6.6.6"));
    let rels = rel.to_string_lossy().into_owned();
    let sends = r.sends();
    let o = code(v, &["host", "install", "nugget", "--from", &rels], 1);
    assert!(
        out(&o).contains(&format!("has no {this}")),
        "it names the file needed: {}",
        out(&o)
    );
    assert_eq!(r.sends(), sends);
    let mine = source(&rel, &this, &stand_in("3.0.0"));
    let o = code(
        v,
        &["--json", "host", "install", "nugget", "--from", &rels],
        0,
    );
    let j = &json_of(&o)[0];
    assert_eq!(j["version"], "3.0.0", "{j:#}");
    assert_eq!(j["source"], mine.to_string_lossy().as_ref());
    assert_eq!(j["platform"], format!("Linux {}", std::env::consts::ARCH));

    // an ELF program for another machine type: refused before sending
    let mut elf = vec![0x7f, b'E', b'L', b'F', 2, 1, 1, 0];
    elf.resize(18, 0);
    let em: u16 = if std::env::consts::ARCH == "aarch64" {
        62
    } else {
        183
    };
    elf.extend_from_slice(&em.to_le_bytes());
    elf.resize(4096, 0);
    let wrong = r.src.path().join("wrong");
    std::fs::write(&wrong, &elf).unwrap();
    let sends = r.sends();
    let o = code(
        v,
        &[
            "host",
            "install",
            "nugget",
            "--from",
            &wrong.to_string_lossy(),
        ],
        1,
    );
    assert!(
        out(&o).contains("is a program for") && out(&o).contains("nothing was sent"),
        "{}",
        out(&o)
    );
    assert_eq!(r.sends(), sends);
    assert_eq!(
        std::fs::read(&target).unwrap(),
        std::fs::read(&mine).unwrap()
    );

    // a file that is not there
    let o = code(
        v,
        &["host", "install", "nugget", "--from", "/nonexistent/as"],
        1,
    );
    assert!(out(&o).contains("no such file"), "{}", out(&o));
    assert_eq!(r.sends(), sends);

    // no --from: this program itself (the same kind of machine)
    let o = code(v, &["--json", "host", "install", "nugget"], 0);
    let j = &json_of(&o)[0];
    assert_eq!(j["outcome"], "installed", "{j:#}");
    assert_eq!(j["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(j["previous_version"], "3.0.0");
    let me = std::fs::read(common::BIN).unwrap();
    assert!(std::fs::read(&target).unwrap() == me, "the very bytes");
    assert_eq!(j["bytes"], me.len() as u64);
    assert!(leftovers(&r.home().join("inst")).is_empty());
    live.check();
}

#[test]
fn a_build_that_does_not_run_there_leaves_the_old_one_in_place() {
    let live = LiveGuard::new();
    let r = rig("[hosts.nugget]\nbin = \"~/inst/agent-swarm\"\n");
    let v = &r.viewer;
    let inst = r.home().join("inst");
    let target = inst.join("agent-swarm");
    put_stand_in(&target, "1.0.0");
    let old = std::fs::read(&target).unwrap();
    r.connect("nugget");

    // like a glibc build on a musl machine: the loader is missing
    let broken = source(
        r.src.path(),
        "broken",
        "#!/bin/sh\necho 'cannot execute: required file not found' >&2\nexit 127\n",
    );
    let o = code(
        v,
        &[
            "host",
            "install",
            "nugget",
            "--from",
            &broken.to_string_lossy(),
        ],
        1,
    );
    let text = out(&o);
    assert!(text.contains("does not run on nugget"), "{text}");
    assert!(
        text.contains("required file not found"),
        "its message: {text}"
    );
    assert!(text.contains("the old file is unchanged"), "{text}");
    assert!(
        text.contains(&format!(
            "a static build (agent-swarm-{}-unknown-linux-musl) with --from",
            std::env::consts::ARCH
        )),
        "{text}"
    );
    assert_eq!(std::fs::read(&target).unwrap(), old);
    assert!(leftovers(&inst).is_empty(), "the new one is gone");

    // something that runs but is not agent-swarm
    let other = source(
        r.src.path(),
        "other",
        "#!/bin/sh\nprintf '{\"name\": \"other\", \"version\": \"1\"}\\n'\n",
    );
    let o = code(
        v,
        &[
            "host",
            "install",
            "nugget",
            "--from",
            &other.to_string_lossy(),
        ],
        1,
    );
    assert!(out(&o).contains("does not run on nugget"), "{}", out(&o));
    assert_eq!(std::fs::read(&target).unwrap(), old);
    assert!(leftovers(&inst).is_empty());

    // nothing there before: nothing is left either
    std::fs::remove_file(&target).unwrap();
    let o = code(
        v,
        &[
            "host",
            "install",
            "nugget",
            "--from",
            &broken.to_string_lossy(),
        ],
        1,
    );
    assert!(out(&o).contains("nothing was installed"), "{}", out(&o));
    assert!(!target.exists());
    assert!(leftovers(&inst).is_empty());
    live.check();
}

#[test]
fn a_cut_off_transfer_replaces_nothing() {
    let live = LiveGuard::new();
    let r = rig("[hosts.nugget]\nbin = \"~/inst/agent-swarm\"\n");
    let v = &r.viewer;
    let inst = r.home().join("inst");
    let target = inst.join("agent-swarm");
    put_stand_in(&target, "1.0.0");
    let old = std::fs::read(&target).unwrap();
    r.connect("nugget");
    // a `cat` there that stops after 100 bytes (a connection that broke)
    let tools = r.home().join("cut");
    std::fs::create_dir(&tools).unwrap();
    write_script(
        &tools.join("cat"),
        "#!/bin/sh\n[ \"$1\" = \"--probe\" ] && exit 0\nexec head -c 100\n",
    );
    r.private_path(&[&tools]);
    let big = source(
        r.src.path(),
        "big",
        &(stand_in("2.0.0") + &"#".repeat(5000)),
    );
    let o = code(
        v,
        &[
            "host",
            "install",
            "nugget",
            "--from",
            &big.to_string_lossy(),
        ],
        1,
    );
    assert!(
        out(&o).contains("the file arrived changed or cut off"),
        "{}",
        out(&o)
    );
    assert!(out(&o).contains("the old file is unchanged"), "{}", out(&o));
    assert_eq!(std::fs::read(&target).unwrap(), old);
    assert!(leftovers(&inst).is_empty());
    live.check();
}

/// A bare `bin`: where the remote shell finds it, else `~/.local/bin`
/// there, and `bin` set to that path when the shell does not find it
/// there. Only with the fake: its remote `HOME` is private, and its `PATH`
/// is set here to hold nothing of the real home.
#[test]
fn a_bare_name_goes_where_the_shell_finds_it_or_to_local_bin() {
    let live = LiveGuard::new();
    let r = rig(
        "[hosts.fresh]\nbin = \"agent-swarm\"\n[hosts.onpath]\nbin = \"agent-swarm\"\n\
         [hosts.found]\nbin = \"agent-swarm\"\n",
    );
    let v = &r.viewer;
    let home = r.home();
    assert!(home.starts_with(r.remote.root.path()));
    for h in ["fresh", "onpath", "found"] {
        r.connect(h);
    }
    let tools = home.join("tools");
    std::fs::create_dir(&tools).unwrap();
    r.private_path(&[&tools]);
    // the remote command's HOME is the private one
    let probe = agent_swarm_probe(&r);
    assert_eq!(probe, home.to_string_lossy(), "the remote HOME");

    // not found, and ~/.local/bin is not on its PATH: installed there,
    // `bin` set to it
    let v1 = source(r.src.path(), "v1", &stand_in("1.0.0"));
    let o = code(
        v,
        &["host", "install", "fresh", "--from", &v1.to_string_lossy()],
        0,
    );
    let local = home.join(".local/bin/agent-swarm");
    assert_eq!(
        out(&o),
        "fresh: installed agent-swarm 1.0.0 at ~/.local/bin/agent-swarm (nothing was there before)\n\
         fresh: its shell does not find `agent-swarm` on its PATH; set [hosts.fresh] bin = \
         \"~/.local/bin/agent-swarm\"\n"
    );
    assert_eq!(std::fs::read(&local).unwrap(), std::fs::read(&v1).unwrap());
    let cfg = agent_swarm::core::Config::load(&r.viewer.paths().config_file()).unwrap();
    assert_eq!(cfg.hosts["fresh"].bin, "~/.local/bin/agent-swarm");
    assert_eq!(cfg.hosts["onpath"].bin, "agent-swarm", "only that host");
    // and -H now finds it there
    let o = code(v, &["-H", "fresh", "version"], 0);
    assert_eq!(out(&o), "agent-swarm 1.0.0\n");

    // not found, but ~/.local/bin is on its PATH: the same place, and
    // `bin` stays (the shell finds it once it is there)
    std::fs::remove_file(&local).unwrap();
    r.private_path(&[&tools, &home.join(".local/bin")]);
    let v2 = source(r.src.path(), "v2", &stand_in("2.0.0"));
    let o = code(
        v,
        &[
            "--json",
            "host",
            "install",
            "onpath",
            "--from",
            &v2.to_string_lossy(),
        ],
        0,
    );
    let j = &json_of(&o)[0];
    assert_eq!(j["path"], "~/.local/bin/agent-swarm", "{j:#}");
    assert_eq!(j["placed"], "default");
    assert_eq!(j["bin_set"], Value::Null);
    assert_eq!(j["replaced"], false);
    assert_eq!(std::fs::read(&local).unwrap(), std::fs::read(&v2).unwrap());
    assert!(
        r.config_text()
            .contains("[hosts.onpath]\nbin = \"agent-swarm\"\n")
    );

    // found by the shell elsewhere: replaced there
    r.private_path(&[&tools]);
    put_stand_in(&tools.join("agent-swarm"), "0.5.0");
    let v3 = source(r.src.path(), "v3", &stand_in("3.0.0"));
    let o = code(
        v,
        &[
            "--json",
            "host",
            "install",
            "found",
            "--from",
            &v3.to_string_lossy(),
        ],
        0,
    );
    let j = &json_of(&o)[0];
    assert_eq!(j["path"], "~/tools/agent-swarm", "{j:#}");
    assert_eq!(j["placed"], "found");
    assert_eq!(j["previous_version"], "0.5.0");
    assert_eq!(j["bin_set"], Value::Null);
    assert_eq!(
        std::fs::read(tools.join("agent-swarm")).unwrap(),
        std::fs::read(&v3).unwrap()
    );
    // ~/.local/bin is left as it was
    assert_eq!(std::fs::read(&local).unwrap(), std::fs::read(&v2).unwrap());
    r.fake.set_remote_path(None);
    live.check();
}

/// What the fake's remote shell has as `HOME` (asked through `-H` with a
/// `bin` that is a shell).
fn agent_swarm_probe(r: &Rig) -> String {
    let cfg = agent_swarm::core::Config::load(&r.viewer.paths().config_file()).unwrap();
    let ssh = agent_swarm::core::ssh::Ssh::new(&cfg.ssh, &r.viewer.runtime);
    let host = agent_swarm::core::ssh::Remote::from_config(&cfg, "fresh").unwrap();
    let o = ssh
        .run_line(&host, "printf %s \"$HOME\"", None, None)
        .unwrap();
    assert!(o.success(), "{o:?}");
    o.stdout
}

#[test]
fn update_handles_each_machine_on_its_own() {
    let live = LiveGuard::new();
    let r = rig(
        "[hosts.a]\nbin = \"~/a/agent-swarm\"\n[hosts.b]\nbin = \"~/b/agent-swarm\"\n\
         [hosts.c]\nbin = \"~/c/agent-swarm\"\n[hosts.d]\nbin = \"~/d/agent-swarm\"\n",
    );
    let v = &r.viewer;
    let home = r.home();
    put_stand_in(&home.join("a/agent-swarm"), "1.0.0");
    put_stand_in(&home.join("d/agent-swarm"), "1.0.0");
    std::fs::create_dir(home.join("b")).unwrap();
    put_stand_in(&home.join("c/agent-swarm"), "1.0.0");
    for h in ["a", "b", "d"] {
        r.connect(h);
    }
    // neither names nor --all
    code(v, &["host", "update"], 2);
    code(v, &["host", "update", "a", "--all"], 2);

    // a: updated; b: nothing there, skipped; c: not connected, failed;
    // d: updated (after the failure)
    let v2 = source(r.src.path(), "v2", &stand_in("2.0.0"));
    let o = code(
        v,
        &[
            "host",
            "update",
            "a",
            "b",
            "c",
            "d",
            "--from",
            &v2.to_string_lossy(),
        ],
        1,
    );
    let lines: Vec<String> = out(&o).lines().map(str::to_string).collect();
    assert_eq!(lines.len(), 4, "{lines:?}");
    assert_eq!(
        lines[0],
        "a: installed agent-swarm 2.0.0 at ~/a/agent-swarm (was 1.0.0)"
    );
    assert_eq!(
        lines[1],
        "b: skipped: agent-swarm is not installed there (nothing at ~/b/agent-swarm); install it \
         with `agent-swarm host install b`"
    );
    assert!(
        lines[2].starts_with("c: failed: not connected to c"),
        "{lines:?}"
    );
    assert_eq!(
        lines[3],
        "d: installed agent-swarm 2.0.0 at ~/d/agent-swarm (was 1.0.0)"
    );
    assert!(
        !home.join("b/agent-swarm").exists(),
        "update installs nothing new"
    );
    assert_eq!(
        std::fs::read(home.join("c/agent-swarm")).unwrap(),
        stand_in("1.0.0").into_bytes()
    );

    // --all, --json: the same files now; the not-connected one fails
    let o = code(
        v,
        &[
            "--json",
            "host",
            "update",
            "--all",
            "--from",
            &v2.to_string_lossy(),
        ],
        1,
    );
    let j = json_of(&o);
    let outcomes: Vec<(&str, &str)> = j
        .as_array()
        .unwrap()
        .iter()
        .map(|x| (x["host"].as_str().unwrap(), x["outcome"].as_str().unwrap()))
        .collect();
    assert_eq!(
        outcomes,
        [
            ("a", "same"),
            ("b", "skipped"),
            ("c", "failed"),
            ("d", "same")
        ]
    );
    assert_eq!(j[1]["ok"], true, "a skipped machine is not a failure");
    // all well: exit 0
    r.connect("c");
    let o = code(
        v,
        &[
            "host",
            "update",
            "a",
            "b",
            "c",
            "--from",
            &v2.to_string_lossy(),
        ],
        0,
    );
    assert!(
        out(&o).contains("c: installed agent-swarm 2.0.0"),
        "{}",
        out(&o)
    );
    live.check();
}

#[test]
fn host_list_and_check_show_another_version_and_stay_quick() {
    let r = rig(
        "[hosts.same]\nbin = \"~/bin/agent-swarm\"\n[hosts.old]\nbin = \"~/old/agent-swarm\"\n\
                 [hosts.slow]\nbin = \"~/slow/agent-swarm\"\n[hosts.off]\n",
    );
    let v = &r.viewer;
    pretend_version(&r, "old", "0.0.1");
    // answers after the 2 s `host list` waits
    std::fs::create_dir_all(r.home().join("slow")).unwrap();
    write_script(
        &r.home().join("slow/agent-swarm"),
        "#!/bin/sh\n[ \"$1\" = \"--probe\" ] && exit 0\nexec sleep 4\n",
    );
    // not connected: no version, no call
    let j = v.json(&["host", "list"]);
    assert!(j[0].get("version").is_none(), "{j:#}");
    assert!(
        r.fake.calls().iter().all(|c| c.contains(" -O ")),
        "{:?}",
        r.fake.calls()
    );
    for h in ["same", "old", "slow"] {
        r.connect(h);
    }
    let t = Instant::now();
    let o = code(v, &["--json", "host", "list"], 0);
    assert!(t.elapsed() < secs(8), "{:?}", t.elapsed());
    assert_eq!(err(&o), "", "quiet");
    let j = json_of(&o);
    let by = |n: &str| {
        j.as_array()
            .unwrap()
            .iter()
            .find(|x| x["name"] == n)
            .unwrap()
            .clone()
    };
    assert_eq!(by("same")["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(by("old")["version"], "0.0.1");
    assert!(by("slow").get("version").is_none(), "no answer in time");
    assert!(by("off").get("version").is_none());
    assert_eq!(by("off")["connected"], false);
    let note = format!(
        "it runs agent-swarm 0.0.1, this machine {}",
        env!("CARGO_PKG_VERSION")
    );
    let table = v.run(&["host", "list"]);
    let line = |n: &str| {
        table
            .lines()
            .find(|l| l.starts_with(n))
            .unwrap()
            .to_string()
    };
    assert!(
        line("old").contains(&format!("connected; {note}")),
        "{table}"
    );
    assert!(!line("same").contains("it runs"), "{table}");
    assert!(!line("slow").contains("it runs"), "{table}");
    // host check says the same
    let c = v.json(&["host", "check", "old"]);
    assert!(
        c[0]["notes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n == note.as_str()),
        "{c:#}"
    );
}

#[test]
fn doctor_has_a_section_on_machines_only_when_there_are_some() {
    let names = |env: &Env| -> Vec<String> {
        let o = env.output(&["--json", "doctor"]);
        let j: Value = serde_json::from_slice(&o.stdout).unwrap();
        j["checks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap().to_string())
            .collect()
    };
    // without machines: none of it
    let plain = Env::new();
    let n = names(&plain);
    assert!(n.contains(&"log".to_string()), "{n:?}");
    for x in ["ssh", "runtime dir", "host"] {
        assert!(!n.contains(&x.to_string()), "{n:?}");
    }
    let text = plain.run(&["doctor"]);
    for l in text.lines() {
        let name = l.get(6..19).unwrap_or("").trim();
        assert!(!["ssh", "runtime dir", "host"].contains(&name), "{text}");
    }

    // with machines: ssh, the runtime dir, each machine
    let r = rig(
        "[hosts.up]\nbin = \"~/bin/agent-swarm\"\n[hosts.old]\nbin = \"~/old/agent-swarm\"\n\
                 [hosts.gone]\nbin = \"~/none/agent-swarm\"\n[hosts.dead]\n[hosts.off]\n",
    );
    let v = &r.viewer;
    put_stand_in(&r.home().join("old/agent-swarm"), "0.0.1");
    for h in ["up", "old", "gone", "dead"] {
        r.connect(h);
    }
    // a connection killed hard leaves its socket file
    std::fs::write(r.viewer.runtime.join("ssh/dead.sock"), "stale").unwrap();
    let o = v.output(&["--json", "doctor"]);
    let j: Value = serde_json::from_slice(&o.stdout).unwrap();
    let checks: Vec<(String, String, String)> = j["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            (
                c["name"].as_str().unwrap().to_string(),
                c["level"].as_str().unwrap().to_string(),
                c["message"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    let find = |name: &str, start: &str| {
        checks
            .iter()
            .find(|c| c.0 == name && c.2.starts_with(start))
            .unwrap_or_else(|| panic!("no {name} {start}: {checks:#?}"))
            .clone()
    };
    let ssh = find("ssh", "");
    assert_eq!(ssh.1, "ok", "{ssh:?}");
    assert!(ssh.2.contains("OpenSSH_fake"), "{ssh:?}");
    let rt = find("runtime dir", "");
    assert_eq!(rt.1, "ok", "{rt:?}");
    assert!(rt.2.contains("(private)"), "{rt:?}");
    let up = find("host", "up (ssh up)");
    assert_eq!(up.1, "ok");
    assert!(
        up.2.ends_with(&format!(
            "connected; agent-swarm {} there",
            env!("CARGO_PKG_VERSION")
        )),
        "{up:?}"
    );
    let old = find("host", "old (ssh old)");
    assert_eq!(old.1, "info");
    assert!(old.2.contains("it runs agent-swarm 0.0.1"), "{old:?}");
    let gone = find("host", "gone (ssh gone)");
    assert_eq!(gone.1, "warn");
    assert!(
        gone.2.contains("does not answer there: no agent-swarm at"),
        "{gone:?}"
    );
    let dead = find("host", "dead (ssh dead)");
    assert_eq!(dead.1, "warn");
    assert!(dead.2.contains("a dead control socket"), "{dead:?}");
    let off = find("host", "off (ssh off)");
    assert_eq!(off.1, "info");
    assert!(off.2.contains("not connected"), "{off:?}");
    // the machine section never logs in: no opener ran
    assert_eq!(
        r.fake
            .calls()
            .iter()
            .filter(|c| c.contains("ControlMaster=yes"))
            .count(),
        4,
        "only the four connects of this test"
    );
    // the text form
    let text = v.run(&["doctor"]);
    assert!(text.contains("ok    ssh "), "{text}");
    assert!(
        text.contains("WARN  host          dead (ssh dead): a dead control socket"),
        "{text}"
    );
}

/// `cat`, `mv`, `rm` and `chmod` for the remote shell, in `~/tools` there
/// (put first on its private `PATH`), steered by switch files in the
/// returned gate directory:
///
/// * `cat-dies`: a `cat` that writes a file writes 100 bytes and kills the
///   script that ran it (a session that died in the middle of the send);
/// * `slow-cat`: the next `cat` that writes a file writes 100 bytes, says
///   so in `cat-partial` and goes on only when `cat-go` exists;
/// * `hold-mv`: `mv` says so in `mv-waiting` and waits while it exists;
/// * `mv-then-dies`: `mv` renames, then kills the fake ssh client of its
///   call (the call fails after the rename happened); `dies-before-mv`:
///   the same without renaming;
/// * `mv-fails`, `rm-fails`: they fail as without permission;
/// * `chmod-noop`: `chmod` does nothing (as on a `noexec` file system,
///   where the file cannot be run); `chmod-fails`: it fails as without
///   permission;
/// * `mv-copies-then-dies`: `mv` puts a copy of the new file at the target
///   (another install of the same bytes renamed its own file there), keeps
///   the new file, and kills the fake ssh client of its call;
/// * `late-mv`: `mv` says so in `mv-waiting` and leaves the rename to a
///   process outside the call's process group (the `mv` on the other
///   machine, which a call ended here does not stop); that one renames
///   once `mv-go` exists and then says so in `mv-done`; the call itself
///   waits for `mv-done`;
/// * `cksum-lets-mv-through` (with `late-mv`): the next `cksum` computes
///   its answer, then creates `mv-go`, waits for `mv-done`, and only then
///   prints (the rename happens between the look and what follows it);
/// * `rm-lets-mv-through` (with `late-mv`): the next `rm` of a new file
///   (not the fake ssh's own) creates `mv-go` and waits for `mv-done`
///   before it removes (the rename happens between the remove's test and
///   its unlink).
///
/// Every wait ends after 15 s.
fn tools(r: &Rig) -> PathBuf {
    let tools = r.home().join("tools");
    let gate = r.home().join("gate");
    std::fs::create_dir_all(&tools).unwrap();
    std::fs::create_dir_all(&gate).unwrap();
    let head = format!(
        "#!/bin/sh\n[ \"$1\" = \"--probe\" ] && exit 0\ng={}\nPATH=/usr/bin:/bin; export PATH\n",
        ssh_fixture::q(&gate.to_string_lossy())
    );
    let wait = |cond: &str| {
        format!("i=0; while {cond} && [ $i -lt 300 ]; do sleep 0.05; i=$((i+1)); done\n")
    };
    write_script(
        &tools.join("cat"),
        &format!(
            "{head}if [ -f /dev/stdout ]; then\n\
             if [ -e \"$g/cat-dies\" ]; then dd bs=100 count=1 2>/dev/null; kill -s KILL $PPID; exit 1; fi\n\
             if [ -e \"$g/slow-cat\" ]; then rm -f \"$g/slow-cat\"; dd bs=100 count=1 2>/dev/null; \
             : > \"$g/cat-partial\"; {}fi\nfi\nexec cat \"$@\"\n",
            wait("[ ! -e \"$g/cat-go\" ]")
        ),
    );
    // the fake ssh client this call runs under: the first ancestor whose
    // command line names the fake's directory
    let kill_client = "p=$PPID; while [ \"${p:-1}\" -gt 1 ]; do \
         if tr \"\\000\" \" \" < /proc/$p/cmdline | grep -q agent-swarm-fake-ssh-; then \
         kill -KILL $p; break; fi; p=$(ps -o ppid= -p $p | tr -d \" \"); done\n";
    write_script(
        &tools.join("mv"),
        &format!(
            "{head}if [ -e \"$g/mv-then-dies\" ]; then mv \"$@\" || exit 1; {kill_client}exit 0; fi\n\
             if [ -e \"$g/mv-then-255\" ]; then mv \"$@\" || exit 1; exit 255; fi\n\
             if [ -e \"$g/dies-before-mv\" ]; then {kill_client}exit 1; fi\n\
             if [ -e \"$g/mv-copies-then-dies\" ]; then cp \"$2\" \"$3.copy\" && mv -f \"$3.copy\" \"$3\"; \
             {kill_client}exit 1; fi\n\
             if [ -e \"$g/late-mv\" ]; then \
             setsid sh -c '{}[ -e \"$0/mv-go\" ] && mv \"$@\"; : > \"$0/mv-done\"' \"$g\" \"$@\" \
             </dev/null >/dev/null 2>&1 & : > \"$g/mv-waiting\"; {}exit 0; fi\n\
             [ -e \"$g/mv-fails\" ] && {{ echo \"mv: cannot move: Permission denied\" >&2; exit 1; }}\n\
             if [ -e \"$g/hold-mv\" ]; then : > \"$g/mv-waiting\"; {}fi\nexec mv \"$@\"\n",
            wait("[ ! -e \"$0/mv-go\" ]"),
            wait("[ ! -e \"$g/mv-done\" ]"),
            wait("[ -e \"$g/hold-mv\" ]")
        ),
    );
    write_script(
        &tools.join("cksum"),
        &format!(
            "{head}if [ -e \"$g/cksum-lets-mv-through\" ]; then rm -f \"$g/cksum-lets-mv-through\"; \
             s=$(cksum \"$@\"); : > \"$g/mv-go\"; {}printf \"%s\\n\" \"$s\"; exit 0; fi\n\
             exec cksum \"$@\"\n",
            wait("[ ! -e \"$g/mv-done\" ]")
        ),
    );
    write_script(
        &tools.join("rm"),
        &format!(
            "{head}[ -e \"$g/rm-fails\" ] && {{ echo \"rm: cannot remove: Permission denied\" >&2; exit 1; }}\n\
             case \"$*\" in *.agent-swarm-new.*) if [ -e \"$g/rm-lets-mv-through\" ]; then \
             rm -f \"$g/rm-lets-mv-through\"; : > \"$g/mv-go\"; {}fi ;; esac\n\
             exec rm \"$@\"\n",
            wait("[ ! -e \"$g/mv-done\" ]")
        ),
    );
    write_script(
        &tools.join("chmod"),
        &format!(
            "{head}[ -e \"$g/chmod-noop\" ] && exit 0\n\
             [ -e \"$g/chmod-fails\" ] && {{ echo \"chmod: Operation not permitted\" >&2; exit 1; }}\n\
             exec chmod \"$@\"\n"
        ),
    );
    r.private_path(&[&tools]);
    gate
}

fn switch(gate: &Path, name: &str, on: bool) {
    if on {
        std::fs::write(gate.join(name), "").unwrap();
    } else {
        let _ = std::fs::remove_file(gate.join(name));
    }
}

fn wait_for_file(p: &Path) {
    common::wait_until(&format!("{}", p.display()), secs(30), || p.exists());
}

/// I1: with the same file there nothing is sent, but the rest still
/// happens: a bare `bin` its shell does not find is set.
#[test]
fn the_same_file_still_gets_its_bin_set() {
    let live = LiveGuard::new();
    let r = rig("[hosts.fresh]\nbin = \"agent-swarm\"\n");
    let v = &r.viewer;
    let home = r.home();
    let tools = home.join("tools");
    std::fs::create_dir(&tools).unwrap();
    r.private_path(&[&tools]);
    r.connect("fresh");
    // a first install put the file there, setting `bin` did not happen
    let v1 = source(r.src.path(), "v1", &stand_in("1.0.0"));
    let local = home.join(".local/bin/agent-swarm");
    std::fs::create_dir_all(local.parent().unwrap()).unwrap();
    write_plain(&local, &stand_in("1.0.0"));
    let sends = r.sends();
    let o = code(
        v,
        &["host", "install", "fresh", "--from", &v1.to_string_lossy()],
        0,
    );
    assert_eq!(
        out(&o),
        "fresh: already the same file at ~/.local/bin/agent-swarm (agent-swarm 1.0.0); nothing sent\n\
         fresh: its shell does not find `agent-swarm` on its PATH; set [hosts.fresh] bin = \
         \"~/.local/bin/agent-swarm\"\n"
    );
    assert_eq!(r.sends(), sends, "nothing sent");
    let cfg = agent_swarm::core::Config::load(&r.viewer.paths().config_file()).unwrap();
    assert_eq!(cfg.hosts["fresh"].bin, "~/.local/bin/agent-swarm");
    let o = code(v, &["-H", "fresh", "version"], 0);
    assert_eq!(out(&o), "agent-swarm 1.0.0\n");
    r.fake.set_remote_path(None);
    live.check();
}

/// I1: the same bytes without the execute bits are made executable, and
/// the command says so.
#[test]
fn the_same_file_not_executable_is_made_executable() {
    let live = LiveGuard::new();
    let r = rig("[hosts.nugget]\nbin = \"~/inst/agent-swarm\"\n");
    let v = &r.viewer;
    let target = r.home().join("inst/agent-swarm");
    std::fs::create_dir_all(target.parent().unwrap()).unwrap();
    let v1 = source(r.src.path(), "v1", &stand_in("1.0.0"));
    std::fs::write(&target, stand_in("1.0.0")).unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
    r.connect("nugget");
    let sends = r.sends();
    let o = code(
        v,
        &["host", "install", "nugget", "--from", &v1.to_string_lossy()],
        0,
    );
    assert_eq!(
        out(&o),
        "nugget: already the same file at ~/inst/agent-swarm (agent-swarm 1.0.0); nothing sent; \
         made it executable (it was not)\n"
    );
    assert_eq!(mode_of(&target), 0o755);
    assert_eq!(r.sends(), sends, "nothing sent");
    // --json says so too; executable already: nothing to do
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
    let o = code(
        v,
        &[
            "--json",
            "host",
            "install",
            "nugget",
            "--from",
            &v1.to_string_lossy(),
        ],
        0,
    );
    let j = &json_of(&o)[0];
    assert_eq!(j["outcome"], "same", "{j:#}");
    assert_eq!(j["made_executable"], true, "{j:#}");
    assert_eq!(j["version"], "1.0.0");
    assert_eq!(mode_of(&target), 0o755);
    let o = code(
        v,
        &[
            "--json",
            "host",
            "install",
            "nugget",
            "--from",
            &v1.to_string_lossy(),
        ],
        0,
    );
    assert_eq!(json_of(&o)[0]["made_executable"], false);
    live.check();
}

/// I2: two installs to one machine at the same time. Run A has sent and
/// checked its file and waits at the rename; run B sends meanwhile (its
/// `cat` stops halfway); then A renames, then B finishes. The target ends
/// as a complete, executable file that answers.
#[test]
fn two_installs_at_once_leave_a_working_file() {
    let live = LiveGuard::new();
    let r = rig("[hosts.nugget]\nbin = \"~/inst/agent-swarm\"\n");
    let v = &r.viewer;
    let inst = r.home().join("inst");
    let target = inst.join("agent-swarm");
    put_stand_in(&target, "1.0.0");
    r.connect("nugget");
    let gate = tools(&r);
    let a = source(r.src.path(), "a", &stand_in("2.0.0"));
    let b = source(
        r.src.path(),
        "b",
        &(stand_in("3.0.0") + &"#".repeat(3000) + "\n"),
    );
    switch(&gate, "hold-mv", true);
    let (oa, ob) = std::thread::scope(|s| {
        let ta =
            s.spawn(|| v.output(&["host", "install", "nugget", "--from", &a.to_string_lossy()]));
        wait_for_file(&gate.join("mv-waiting"));
        switch(&gate, "slow-cat", true);
        let tb =
            s.spawn(|| v.output(&["host", "install", "nugget", "--from", &b.to_string_lossy()]));
        wait_for_file(&gate.join("cat-partial"));
        switch(&gate, "hold-mv", false);
        let oa = ta.join().unwrap();
        switch(&gate, "cat-go", true);
        (oa, tb.join().unwrap())
    });
    let now = std::fs::read(&target).unwrap();
    let (fa, fb) = (std::fs::read(&a).unwrap(), std::fs::read(&b).unwrap());
    assert!(
        now == fa || now == fb,
        "a complete file at the target ({} bytes)\nA: {}{}\nB: {}{}",
        now.len(),
        out(&oa),
        err(&oa),
        out(&ob),
        err(&ob)
    );
    assert_eq!(mode_of(&target), 0o755, "A: {}\nB: {}", out(&oa), out(&ob));
    for o in [&oa, &ob] {
        assert!(
            o.status.success() || out(o).contains("the old file is unchanged"),
            "a run ends well or fails cleanly: {}",
            out(o)
        );
    }
    assert!(
        oa.status.success() || ob.status.success(),
        "{} {}",
        out(&oa),
        out(&ob)
    );
    assert!(leftovers(&inst).is_empty(), "{:?}", leftovers(&inst));
    r.fake.set_remote_path(None);
    let o = code(v, &["-H", "nugget", "version"], 0);
    assert!(
        ["agent-swarm 2.0.0\n", "agent-swarm 3.0.0\n"].contains(&out(&o).as_str()),
        "{}",
        out(&o)
    );
    live.check();
}

/// I3: a rename that fails removes the new file, and the message says what
/// state the machine is in; when removing fails too, where it is left.
#[test]
fn a_failed_rename_removes_the_new_file_and_says_so() {
    let live = LiveGuard::new();
    let r = rig("[hosts.nugget]\nbin = \"~/inst/agent-swarm\"\n");
    let v = &r.viewer;
    let inst = r.home().join("inst");
    let target = inst.join("agent-swarm");
    put_stand_in(&target, "1.0.0");
    let old = std::fs::read(&target).unwrap();
    r.connect("nugget");
    let gate = tools(&r);
    let v2 = source(r.src.path(), "v2", &stand_in("2.0.0"));
    switch(&gate, "mv-fails", true);
    let o = code(
        v,
        &["host", "install", "nugget", "--from", &v2.to_string_lossy()],
        1,
    );
    let text = out(&o);
    assert!(
        text.contains("renaming the new file failed there"),
        "{text}"
    );
    assert!(text.contains("the old file is unchanged"), "{text}");
    assert!(
        text.contains("the new file ~/inst/agent-swarm.agent-swarm-new."),
        "{text}"
    );
    assert!(text.contains("was removed"), "{text}");
    assert_eq!(std::fs::read(&target).unwrap(), old);
    assert!(leftovers(&inst).is_empty(), "{:?}", leftovers(&inst));
    // removing it fails as well: it says where it is left
    switch(&gate, "rm-fails", true);
    let o = code(
        v,
        &["host", "install", "nugget", "--from", &v2.to_string_lossy()],
        1,
    );
    let text = out(&o);
    let left = leftovers(&inst);
    assert_eq!(left.len(), 1, "{left:?}");
    let name = left[0].file_name().unwrap().to_string_lossy().into_owned();
    assert!(text.contains("the old file is unchanged"), "{text}");
    assert!(
        text.contains(&format!("may be left at ~/inst/{name}")),
        "{text}"
    );
    assert_eq!(std::fs::read(&target).unwrap(), old);
    r.fake.set_remote_path(None);
    live.check();
}

/// I3: a send whose session dies in the middle leaves no partial file.
#[test]
fn a_send_that_dies_leaves_no_partial_file() {
    let live = LiveGuard::new();
    let r = rig("[hosts.nugget]\nbin = \"~/inst/agent-swarm\"\n");
    let v = &r.viewer;
    let inst = r.home().join("inst");
    let target = inst.join("agent-swarm");
    put_stand_in(&target, "1.0.0");
    let old = std::fs::read(&target).unwrap();
    r.connect("nugget");
    let gate = tools(&r);
    switch(&gate, "cat-dies", true);
    let v2 = source(r.src.path(), "v2", &stand_in("2.0.0"));
    let o = code(
        v,
        &["host", "install", "nugget", "--from", &v2.to_string_lossy()],
        1,
    );
    let text = out(&o);
    assert!(text.contains("writing the new file failed there"), "{text}");
    assert!(text.contains("the old file is unchanged"), "{text}");
    assert!(text.contains("was removed"), "{text}");
    assert_eq!(std::fs::read(&target).unwrap(), old);
    assert!(leftovers(&inst).is_empty(), "{:?}", leftovers(&inst));
    r.fake.set_remote_path(None);
    live.check();
}

/// I4: a file that cannot be executed in that directory gets no advice to
/// use a static build.
#[test]
fn the_static_build_advice_only_when_the_file_is_for_another_machine() {
    let live = LiveGuard::new();
    let r = rig("[hosts.nugget]\nbin = \"~/inst/agent-swarm\"\n");
    let v = &r.viewer;
    let inst = r.home().join("inst");
    let target = inst.join("agent-swarm");
    put_stand_in(&target, "1.0.0");
    let old = std::fs::read(&target).unwrap();
    r.connect("nugget");
    let gate = tools(&r);
    let v2 = source(r.src.path(), "v2", &stand_in("2.0.0"));
    // like noexec: 126, "Permission denied"
    switch(&gate, "chmod-noop", true);
    let o = code(
        v,
        &["host", "install", "nugget", "--from", &v2.to_string_lossy()],
        1,
    );
    let text = out(&o);
    assert!(
        text.contains("cannot be executed in that directory"),
        "{text}"
    );
    assert!(text.contains("noexec"), "{text}");
    assert!(!text.contains("static build"), "{text}");
    assert!(text.contains("the old file is unchanged"), "{text}");
    assert_eq!(std::fs::read(&target).unwrap(), old);
    assert!(leftovers(&inst).is_empty());
    r.fake.set_remote_path(None);
    live.check();
}

/// I4: a run check that could not be made (here: its time limit) gets no
/// advice to use a static build. Only this test has a short limit.
#[test]
fn a_run_check_that_could_not_be_made_says_so() {
    let live = LiveGuard::new();
    let r = rig_with_timeout("[hosts.nugget]\nbin = \"~/inst/agent-swarm\"\n", 5_000);
    let v = &r.viewer;
    let inst = r.home().join("inst");
    let target = inst.join("agent-swarm");
    put_stand_in(&target, "1.0.0");
    let old = std::fs::read(&target).unwrap();
    r.connect("nugget");
    let slow = source(r.src.path(), "slow", "exec sleep 10\n");
    let t = Instant::now();
    let o = code(
        v,
        &[
            "host",
            "install",
            "nugget",
            "--from",
            &slow.to_string_lossy(),
        ],
        1,
    );
    let text = out(&o);
    assert!(t.elapsed() < secs(20), "{:?}", t.elapsed());
    assert!(text.contains("the check could not be made"), "{text}");
    assert!(text.contains("timed out"), "{text}");
    assert!(!text.contains("static build"), "{text}");
    assert!(text.contains("the old file is unchanged"), "{text}");
    assert_eq!(std::fs::read(&target).unwrap(), old);
    assert!(leftovers(&inst).is_empty());
    live.check();
}

/// J1: the noexec case is recognised whatever the login shell there says:
/// the run check goes through `sh -c` in the C locale. The login shell
/// here answers every line that is not `sh -c …` as zsh does for a file it
/// cannot execute.
#[test]
fn the_noexec_case_does_not_depend_on_the_login_shell() {
    let live = LiveGuard::new();
    let r = rig("[hosts.nugget]\nbin = \"~/inst/agent-swarm\"\n");
    let v = &r.viewer;
    let inst = r.home().join("inst");
    let target = inst.join("agent-swarm");
    put_stand_in(&target, "1.0.0");
    r.connect("nugget");
    let gate = tools(&r);
    switch(&gate, "chmod-noop", true);
    let zsh = r.home().join("zsh-like");
    write_script(
        &zsh,
        "#!/bin/sh\n[ \"$1\" = \"--probe\" ] && exit 0\n\
         case \"$2\" in \"sh -c \"*) exec /bin/sh -c \"$2\" ;; esac\n\
         echo \"zsh:1: permission denied: ${2%% *}\" >&2\nexit 126\n",
    );
    r.fake.set_to("login-shell", &zsh.to_string_lossy());
    let v2 = source(r.src.path(), "v2", &stand_in("2.0.0"));
    let o = code(
        v,
        &["host", "install", "nugget", "--from", &v2.to_string_lossy()],
        1,
    );
    let text = out(&o);
    assert!(
        text.contains("cannot be executed in that directory"),
        "{text}"
    );
    assert!(!text.contains("static build"), "{text}");
    let calls = r.fake.calls();
    assert!(
        calls
            .iter()
            .any(|c| c.contains("sh -c") && c.contains("LC_ALL=C") && c.contains("version --json")),
        "{calls:#?}"
    );
    assert!(leftovers(&inst).is_empty());
    r.fake.set("login-shell", false);
    r.fake.set_remote_path(None);
    live.check();
}

/// J3: a rename whose call fails after the rename happened reports the
/// truth (it looks); one whose call fails before says the old file is
/// unchanged.
#[test]
fn a_rename_whose_call_fails_looks_at_what_happened() {
    let live = LiveGuard::new();
    let r = rig("[hosts.nugget]\nbin = \"~/inst/agent-swarm\"\n");
    let v = &r.viewer;
    let inst = r.home().join("inst");
    let target = inst.join("agent-swarm");
    put_stand_in(&target, "1.0.0");
    let old = std::fs::read(&target).unwrap();
    r.connect("nugget");
    let gate = tools(&r);
    let v2 = source(r.src.path(), "v2", &stand_in("2.0.0"));
    // the call dies before the rename: nothing replaced, the new file goes
    switch(&gate, "dies-before-mv", true);
    let o = code(
        v,
        &["host", "install", "nugget", "--from", &v2.to_string_lossy()],
        1,
    );
    let text = out(&o);
    assert!(text.contains("the old file is unchanged"), "{text}");
    assert!(text.contains("was removed"), "{text}");
    assert!(!text.contains("not known"), "{text}");
    assert_eq!(std::fs::read(&target).unwrap(), old);
    assert!(leftovers(&inst).is_empty(), "{:?}", leftovers(&inst));
    switch(&gate, "dies-before-mv", false);
    // the call dies after the rename: it was installed
    switch(&gate, "mv-then-dies", true);
    let o = code(
        v,
        &["host", "install", "nugget", "--from", &v2.to_string_lossy()],
        0,
    );
    assert_eq!(
        out(&o),
        "nugget: installed agent-swarm 2.0.0 at ~/inst/agent-swarm (was 1.0.0)\n"
    );
    assert_eq!(std::fs::read(&target).unwrap(), std::fs::read(&v2).unwrap());
    assert!(leftovers(&inst).is_empty(), "{:?}", leftovers(&inst));
    r.fake.set_remote_path(None);
    live.check();
}

/// Review J6: a rename whose call ended with 255 (ssh's own code: the call
/// was cut off, the remote `sh` or `mv` perhaps ended by a signal after the
/// rename) is not taken for a failed `mv`: it looks at what happened.
#[test]
fn a_rename_whose_call_ends_with_255_looks_at_what_happened() {
    let live = LiveGuard::new();
    let r = rig("[hosts.nugget]\nbin = \"~/inst/agent-swarm\"\n");
    let v = &r.viewer;
    let inst = r.home().join("inst");
    let target = inst.join("agent-swarm");
    put_stand_in(&target, "1.0.0");
    r.connect("nugget");
    let gate = tools(&r);
    let v2 = source(r.src.path(), "v2", &stand_in("2.0.0"));
    switch(&gate, "mv-then-255", true);
    let o = code(
        v,
        &["host", "install", "nugget", "--from", &v2.to_string_lossy()],
        0,
    );
    assert_eq!(
        out(&o),
        "nugget: installed agent-swarm 2.0.0 at ~/inst/agent-swarm (was 1.0.0)\n"
    );
    assert_eq!(std::fs::read(&target).unwrap(), std::fs::read(&v2).unwrap());
    assert!(leftovers(&inst).is_empty(), "{:?}", leftovers(&inst));
    r.fake.set_remote_path(None);
    live.check();
}

/// Review finding 2: the rename call runs into its time limit here, the
/// look finds the new file still there, and the `mv` there finishes right
/// after the look: the report does not say the old file is unchanged.
#[test]
fn a_rename_that_finishes_after_the_look_is_not_reported_as_unchanged() {
    let live = LiveGuard::new();
    let r = rig_with_timeout("[hosts.nugget]\nbin = \"~/inst/agent-swarm\"\n", 4_000);
    let v = &r.viewer;
    let inst = r.home().join("inst");
    let target = inst.join("agent-swarm");
    put_stand_in(&target, "1.0.0");
    r.connect("nugget");
    let gate = tools(&r);
    let v2 = source(r.src.path(), "v2", &stand_in("2.0.0"));
    switch(&gate, "late-mv", true);
    let o = std::thread::scope(|s| {
        let t =
            s.spawn(|| v.output(&["host", "install", "nugget", "--from", &v2.to_string_lossy()]));
        wait_for_file(&gate.join("mv-waiting"));
        switch(&gate, "cksum-lets-mv-through", true);
        t.join().unwrap()
    });
    wait_for_file(&gate.join("mv-done"));
    let text = out(&o);
    assert_eq!(o.status.code(), Some(1), "{text}{}", err(&o));
    assert!(text.contains("timed out"), "{text}");
    assert!(!text.contains("the old file is unchanged"), "{text}");
    assert!(
        text.contains("whether ~/inst/agent-swarm was replaced is not known"),
        "{text}"
    );
    assert!(text.contains("no new file was left"), "{text}");
    assert_eq!(std::fs::read(&target).unwrap(), std::fs::read(&v2).unwrap());
    assert!(leftovers(&inst).is_empty(), "{:?}", leftovers(&inst));
    for g in ["late-mv", "mv-go", "mv-done", "mv-waiting"] {
        switch(&gate, g, false);
    }
    r.fake.set_remote_path(None);
    live.check();
}

/// Review finding (third round) 1: the rename call runs into its time
/// limit, the look still finds the new file, and the `mv` there renames it
/// between the remove's test and its unlink: the remove removed nothing,
/// so the report does not say the old file is unchanged (the target is the
/// new file now).
#[test]
fn a_rename_that_finishes_during_the_remove_is_not_reported_as_unchanged() {
    let live = LiveGuard::new();
    let r = rig_with_timeout("[hosts.nugget]\nbin = \"~/inst/agent-swarm\"\n", 4_000);
    let v = &r.viewer;
    let inst = r.home().join("inst");
    let target = inst.join("agent-swarm");
    put_stand_in(&target, "1.0.0");
    r.connect("nugget");
    let gate = tools(&r);
    let v2 = source(r.src.path(), "v2", &stand_in("2.0.0"));
    switch(&gate, "late-mv", true);
    let o = std::thread::scope(|s| {
        let t =
            s.spawn(|| v.output(&["host", "install", "nugget", "--from", &v2.to_string_lossy()]));
        wait_for_file(&gate.join("mv-waiting"));
        switch(&gate, "rm-lets-mv-through", true);
        t.join().unwrap()
    });
    wait_for_file(&gate.join("mv-done"));
    let text = out(&o);
    assert_eq!(o.status.code(), Some(1), "{text}{}", err(&o));
    assert!(text.contains("timed out"), "{text}");
    assert!(!gate.join("rm-lets-mv-through").exists(), "the remove ran");
    assert!(!text.contains("the old file is unchanged"), "{text}");
    assert!(!text.contains("was removed"), "{text}");
    assert!(
        text.contains("whether ~/inst/agent-swarm was replaced is not known"),
        "{text}"
    );
    assert!(text.contains("no new file was left"), "{text}");
    assert_eq!(std::fs::read(&target).unwrap(), std::fs::read(&v2).unwrap());
    assert!(leftovers(&inst).is_empty(), "{:?}", leftovers(&inst));
    for g in ["late-mv", "mv-go", "mv-done", "mv-waiting"] {
        switch(&gate, g, false);
    }
    r.fake.set_remote_path(None);
    live.check();
}

/// Review finding 3: the rename call fails before this run's `mv` ran,
/// while the same bytes reached the target another way (another install
/// of the same file at the same time): installed, and this run's new file
/// is not left behind.
#[test]
fn a_rename_call_that_failed_while_the_same_file_arrived_leaves_nothing() {
    let live = LiveGuard::new();
    let r = rig("[hosts.nugget]\nbin = \"~/inst/agent-swarm\"\n");
    let v = &r.viewer;
    let inst = r.home().join("inst");
    let target = inst.join("agent-swarm");
    put_stand_in(&target, "1.0.0");
    r.connect("nugget");
    let gate = tools(&r);
    let v2 = source(r.src.path(), "v2", &stand_in("2.0.0"));
    switch(&gate, "mv-copies-then-dies", true);
    let o = code(
        v,
        &["host", "install", "nugget", "--from", &v2.to_string_lossy()],
        0,
    );
    assert_eq!(
        out(&o),
        "nugget: installed agent-swarm 2.0.0 at ~/inst/agent-swarm (was 1.0.0)\n"
    );
    assert_eq!(std::fs::read(&target).unwrap(), std::fs::read(&v2).unwrap());
    assert!(leftovers(&inst).is_empty(), "{:?}", leftovers(&inst));
    r.fake.set_remote_path(None);
    live.check();
}

/// J3: a send that created nothing does not say a new file was removed.
#[test]
fn a_send_that_created_nothing_says_so() {
    let live = LiveGuard::new();
    let r = rig("[hosts.nugget]\nbin = \"~/ro/agent-swarm\"\n");
    let v = &r.viewer;
    let ro = r.home().join("ro");
    let target = ro.join("agent-swarm");
    put_stand_in(&target, "1.0.0");
    std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
    r.connect("nugget");
    let v2 = source(r.src.path(), "v2", &stand_in("2.0.0"));
    let o = v.output(&["host", "install", "nugget", "--from", &v2.to_string_lossy()]);
    std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();
    let text = out(&o);
    assert_eq!(o.status.code(), Some(1), "{text}");
    assert!(text.contains("writing the new file failed there"), "{text}");
    assert!(text.contains("the old file is unchanged"), "{text}");
    assert!(!text.contains("was removed"), "{text}");
    assert!(text.contains("no new file was left"), "{text}");
    assert!(leftovers(&ro).is_empty());
    live.check();
}

/// Review finding 6: the connection is gone before the send starts (its
/// control socket vanished between two steps): nothing was sent, and the
/// report does not send the user looking for a new file.
#[test]
fn a_send_that_never_started_says_nothing_was_sent() {
    let live = LiveGuard::new();
    let r = rig("[hosts.nugget]\nbin = \"~/inst/agent-swarm\"\n");
    let v = &r.viewer;
    let inst = r.home().join("inst");
    let target = inst.join("agent-swarm");
    std::fs::create_dir_all(&inst).unwrap();
    // asked for its version, the old file removes this side's control
    // socket (the fake's connection) and answers
    let sock = r.viewer.runtime.join("ssh/nugget.sock");
    let old_text = format!(
        "[ \"$1\" = \"--probe\" ] && exit 0\n\
         if [ \"$1\" = version ]; then rm -f {}; echo \"agent-swarm 1.0.0\"; exit 0; fi\nexit 3\n",
        ssh_fixture::q(&sock.to_string_lossy())
    );
    write_plain(&target, &old_text);
    r.connect("nugget");
    assert!(sock.exists(), "{}", sock.display());
    let v2 = source(r.src.path(), "v2", &stand_in("2.0.0"));
    let sends = r.sends();
    let o = code(
        v,
        &["host", "install", "nugget", "--from", &v2.to_string_lossy()],
        1,
    );
    let text = out(&o);
    assert!(text.contains("not connected to nugget"), "{text}");
    assert!(text.contains("nothing was sent"), "{text}");
    assert!(!text.contains("may be left"), "{text}");
    assert!(text.contains("the old file is unchanged"), "{text}");
    assert_eq!(r.sends(), sends, "no send call");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), old_text);
    assert!(leftovers(&inst).is_empty(), "{:?}", leftovers(&inst));
    live.check();
}

/// I5: a file at the target that does not return from `version` does not
/// block the install.
#[test]
fn a_target_that_hangs_on_version_does_not_block_the_install() {
    let live = LiveGuard::new();
    let r = rig("[hosts.nugget]\nbin = \"~/inst/agent-swarm\"\n");
    let v = &r.viewer;
    let inst = r.home().join("inst");
    let target = inst.join("agent-swarm");
    std::fs::create_dir_all(&inst).unwrap();
    write_plain(
        &target,
        "[ \"$1\" = \"--probe\" ] && exit 0\nexec sleep 12\n",
    );
    r.connect("nugget");
    let v1 = source(r.src.path(), "v1", &stand_in("1.0.0"));
    let t = Instant::now();
    let o = code(
        v,
        &[
            "--json",
            "host",
            "install",
            "nugget",
            "--from",
            &v1.to_string_lossy(),
        ],
        0,
    );
    assert!(t.elapsed() < secs(9), "{:?}", t.elapsed());
    let j = &json_of(&o)[0];
    assert_eq!(j["outcome"], "installed", "{j:#}");
    assert_eq!(j["replaced"], true);
    assert_eq!(j["previous_version"], Value::Null);
    assert_eq!(std::fs::read(&target).unwrap(), std::fs::read(&v1).unwrap());
    live.check();
}

/// Review finding 5: the report says of the file it replaced only what is
/// known. A file that is not executable is never asked for its version, so
/// it is not said to have answered as something else.
#[test]
fn a_replaced_file_that_was_never_asked_is_not_said_to_have_answered() {
    let live = LiveGuard::new();
    let r = rig("[hosts.nugget]\nbin = \"~/inst/agent-swarm\"\n");
    let v = &r.viewer;
    let inst = r.home().join("inst");
    let target = inst.join("agent-swarm");
    std::fs::create_dir_all(&inst).unwrap();
    // an agent-swarm there, but not executable: never run
    std::fs::write(&target, stand_in("1.0.0")).unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
    r.connect("nugget");
    let v2 = source(r.src.path(), "v2", &stand_in("2.0.0"));
    let o = code(
        v,
        &["host", "install", "nugget", "--from", &v2.to_string_lossy()],
        0,
    );
    let text = out(&o);
    assert!(!text.contains("did not answer as agent-swarm"), "{text}");
    assert_eq!(
        text,
        "nugget: installed agent-swarm 2.0.0 at ~/inst/agent-swarm (replaced a file that was \
         not executable; its version was not asked)\n"
    );
    assert_eq!(std::fs::read(&target).unwrap(), std::fs::read(&v2).unwrap());
    // executable, but it prints nothing: no version, not "another answer"
    write_plain(&target, "exit 0\n");
    let o = code(
        v,
        &["host", "install", "nugget", "--from", &v2.to_string_lossy()],
        0,
    );
    assert!(
        out(&o).ends_with("(replaced a file that gave no version)\n"),
        "{}",
        out(&o)
    );
    live.check();
}

/// I6: a symbolic link or a script (a wrapper) at the target is refused;
/// for `update --all` that machine fails and the others go on.
#[test]
fn a_link_or_a_wrapper_at_the_target_is_refused() {
    let live = LiveGuard::new();
    let r = rig(
        "[hosts.link]\nbin = \"~/l/agent-swarm\"\n[hosts.wrap]\nbin = \"~/w/agent-swarm\"\n\
         [hosts.plain]\nbin = \"~/p/agent-swarm\"\n",
    );
    let v = &r.viewer;
    let home = r.home();
    for h in ["link", "wrap", "plain"] {
        r.connect(h);
    }
    let real = home.join("real/agent-swarm");
    put_stand_in(&real, "1.0.0");
    std::fs::create_dir(home.join("l")).unwrap();
    let link = home.join("l/agent-swarm");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let wrapper = home.join("w/agent-swarm");
    std::fs::create_dir(home.join("w")).unwrap();
    write_script(
        &wrapper,
        &format!(
            "#!/bin/sh\n[ \"$1\" = \"--probe\" ] && exit 0\nAGENT_SWARM_DATA_DIR=/x; export AGENT_SWARM_DATA_DIR\nexec {} \"$@\"\n",
            ssh_fixture::q(&real.to_string_lossy())
        ),
    );
    let wrapper_text = std::fs::read(&wrapper).unwrap();
    put_stand_in(&home.join("p/agent-swarm"), "1.0.0");
    let v2 = source(r.src.path(), "v2", &stand_in("2.0.0"));
    let v2s = v2.to_string_lossy().into_owned();

    let o = code(v, &["host", "install", "link", "--from", &v2s], 1);
    let text = out(&o);
    assert!(
        text.contains(&format!(
            "~/l/agent-swarm there is a symbolic link to {}",
            real.display()
        )),
        "{text}"
    );
    assert!(text.contains("nothing was changed"), "{text}");
    assert!(text.contains("[hosts.link] bin"), "{text}");
    assert!(
        std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        std::fs::read(&real).unwrap(),
        stand_in("1.0.0").into_bytes()
    );

    let o = code(v, &["host", "install", "wrap", "--from", &v2s], 1);
    let text = out(&o);
    assert!(
        text.contains("~/w/agent-swarm there is a script (it starts with `#!`)"),
        "{text}"
    );
    assert!(text.contains("nothing was changed"), "{text}");
    assert!(text.contains("[hosts.wrap] bin"), "{text}");
    assert_eq!(std::fs::read(&wrapper).unwrap(), wrapper_text);

    // update --all: those two fail, the other one is updated
    let o = code(v, &["host", "update", "--all", "--from", &v2s], 1);
    let lines: Vec<String> = out(&o).lines().map(str::to_string).collect();
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert!(
        lines[0].starts_with("link: failed: ~/l/agent-swarm there is a symbolic link"),
        "{lines:?}"
    );
    assert_eq!(
        lines[1],
        "plain: installed agent-swarm 2.0.0 at ~/p/agent-swarm (was 1.0.0)"
    );
    assert!(
        lines[2].starts_with("wrap: failed: ~/w/agent-swarm there is a script"),
        "{lines:?}"
    );
    assert!(
        std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(std::fs::read(&wrapper).unwrap(), wrapper_text);
    live.check();
}

/// I7: a path from the other machine reaches the log cleaned.
#[test]
fn a_path_from_there_is_logged_cleaned() {
    let live = LiveGuard::new();
    let r = rig("[hosts.found]\nbin = \"agent-swarm\"\n");
    let v = &r.viewer;
    let odd = r.home().join("t\u{1b}[31mx");
    std::fs::create_dir(&odd).unwrap();
    r.private_path(&[&odd]);
    put_stand_in(&odd.join("agent-swarm"), "1.0.0");
    r.connect("found");
    let v2 = source(r.src.path(), "v2", &stand_in("2.0.0"));
    let o = code(
        v,
        &["host", "install", "found", "--from", &v2.to_string_lossy()],
        0,
    );
    assert!(!out(&o).contains('\u{1b}'), "{}", out(&o));
    assert_eq!(
        std::fs::read(odd.join("agent-swarm")).unwrap(),
        std::fs::read(&v2).unwrap()
    );
    let log = std::fs::read_to_string(r.viewer.paths().log_file()).unwrap();
    assert!(log.contains("installed at"), "{log}");
    assert!(!log.contains('\u{1b}'), "{log:?}");
    r.fake.set_remote_path(None);
    live.check();
}

/// A stand-in that answers only under its temporary name (the run check)
/// and no longer once it is at the target: `version` fails there.
fn answers_only_under_its_new_name(version: &str) -> String {
    format!(
        "case \"$0\" in *.agent-swarm-new.*) ;; *) [ \"$1\" = \"--probe\" ] && exit 0; \
         echo \"only under its new name\" >&2; exit 3 ;; esac\n{}",
        stand_in(version)
    )
}

/// After the rename agent-swarm must answer through `bin`: a file that
/// does not, a `bin` that cannot be set, and a `bin` set that still does
/// not answer are each reported as what they are.
#[test]
fn after_the_rename_agent_swarm_must_answer_through_bin() {
    let live = LiveGuard::new();
    let r =
        rig("[hosts.path]\nbin = \"~/inst/agent-swarm\"\n[hosts.bare]\nbin = \"agent-swarm\"\n");
    let v = &r.viewer;
    let home = r.home();
    std::fs::create_dir_all(home.join("inst")).unwrap();
    let tools = home.join("tools");
    std::fs::create_dir(&tools).unwrap();
    r.private_path(&[&tools]);
    for h in ["path", "bare"] {
        r.connect(h);
    }
    let odd = source(
        r.src.path(),
        "odd",
        &answers_only_under_its_new_name("2.0.0"),
    );
    let odds = odd.to_string_lossy().into_owned();

    // a path: the run check passed, `bin` does not answer
    let o = code(v, &["host", "install", "path", "--from", &odds], 1);
    assert_eq!(
        out(&o),
        "path: failed: installed at ~/inst/agent-swarm, but agent-swarm does not answer through \
         [hosts.path] bin = \"~/inst/agent-swarm\": `~/inst/agent-swarm version --json` did not \
         answer as agent-swarm (exit 3): only under its new name\n"
    );
    assert_eq!(
        std::fs::read(home.join("inst/agent-swarm")).unwrap(),
        std::fs::read(&odd).unwrap(),
        "it was installed"
    );

    // a bare name its shell does not find, and the configuration cannot
    // be written
    let v1 = source(r.src.path(), "v1", &stand_in("1.0.0"));
    let cfg_dir = r
        .viewer
        .paths()
        .config_file()
        .parent()
        .unwrap()
        .to_path_buf();
    let before = r.config_text();
    std::fs::set_permissions(&cfg_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    let o = v.output(&["host", "install", "bare", "--from", &v1.to_string_lossy()]);
    std::fs::set_permissions(&cfg_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    let text = out(&o);
    assert_eq!(o.status.code(), Some(1), "{text}{}", err(&o));
    assert!(
        text.starts_with(
            "bare: failed: installed at ~/.local/bin/agent-swarm, but its shell does not find \
             `agent-swarm`, and setting [hosts.bare] bin failed: "
        ),
        "{text}"
    );
    assert_eq!(r.config_text(), before);

    // `bin` set, and it still does not answer there
    let o = code(v, &["host", "install", "bare", "--from", &odds], 1);
    let text = out(&o);
    assert!(
        text.starts_with(
            "bare: failed: installed at ~/.local/bin/agent-swarm and set [hosts.bare] bin to it, \
             but it does not answer there: `~/.local/bin/agent-swarm version --json` did not \
             answer as agent-swarm (exit 3)"
        ),
        "{text}"
    );
    let cfg = agent_swarm::core::Config::load(&r.viewer.paths().config_file()).unwrap();
    assert_eq!(cfg.hosts["bare"].bin, "~/.local/bin/agent-swarm");
    assert!(leftovers(&home.join(".local/bin")).is_empty());
    r.fake.set_remote_path(None);
    live.check();
}

/// Failures before anything is sent: an answer without the marked lines
/// (a login shell that runs nothing), a target that cannot be read, the
/// same file there that cannot be made executable.
#[test]
fn failures_before_the_send_send_nothing_and_say_why() {
    let live = LiveGuard::new();
    let r = rig("[hosts.nugget]\nbin = \"~/inst/agent-swarm\"\n");
    let v = &r.viewer;
    let inst = r.home().join("inst");
    let target = inst.join("agent-swarm");
    std::fs::create_dir_all(&inst).unwrap();
    r.connect("nugget");
    let gate = tools(&r);
    let v1 = source(r.src.path(), "v1", &stand_in("1.0.0"));
    let v1s = v1.to_string_lossy().into_owned();
    let sends = r.sends();

    // a login shell that greets and runs nothing
    let greeter = r.home().join("greeter");
    write_script(
        &greeter,
        "#!/bin/sh\n[ \"$1\" = \"--probe\" ] && exit 0\necho \"Welcome to nowhere\"\nexit 0\n",
    );
    r.fake.set_to("login-shell", &greeter.to_string_lossy());
    let o = code(v, &["host", "install", "nugget", "--from", &v1s], 1);
    r.fake.set("login-shell", false);
    assert_eq!(
        out(&o),
        "nugget: failed: no answer to `uname -s; uname -m` there (got \"Welcome to nowhere\")\n"
    );

    // a target that cannot be read: its checksum fails there
    std::fs::write(&target, "old\n").unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o200)).unwrap();
    let o = code(v, &["host", "install", "nugget", "--from", &v1s], 1);
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(
        out(&o).starts_with("nugget: failed: looking at the target failed there (exit 1)"),
        "{}",
        out(&o)
    );
    assert_eq!(std::fs::read(&target).unwrap(), b"old\n");

    // the same file, not executable, and `chmod` fails
    std::fs::write(&target, stand_in("1.0.0")).unwrap();
    switch(&gate, "chmod-fails", true);
    let o = code(v, &["host", "install", "nugget", "--from", &v1s], 1);
    switch(&gate, "chmod-fails", false);
    assert_eq!(
        out(&o),
        "nugget: failed: the same file is at ~/inst/agent-swarm but is not executable, and making \
         it executable failed there (exit 1): chmod: Operation not permitted\n"
    );
    assert_eq!(mode_of(&target), 0o644);
    assert_eq!(r.sends(), sends, "nothing was sent");
    assert!(leftovers(&inst).is_empty());
    r.fake.set_remote_path(None);
    live.check();
}

/// An empty file, and a file that is no program: sent, and refused by the
/// run check there; nothing is left and the old file stays.
#[test]
fn an_empty_file_or_one_that_is_no_program_is_refused_by_the_run_check() {
    let live = LiveGuard::new();
    let r = rig("[hosts.nugget]\nbin = \"~/inst/agent-swarm\"\n");
    let v = &r.viewer;
    let inst = r.home().join("inst");
    let target = inst.join("agent-swarm");
    put_stand_in(&target, "1.0.0");
    let old = std::fs::read(&target).unwrap();
    r.connect("nugget");
    let empty = source(r.src.path(), "empty", "");
    let text_file = source(r.src.path(), "notes", "these are notes\n");
    // (what `sh` says of an empty file differs: bash calls it an exec
    // format error, dash runs it as an empty script that prints nothing)
    for (f, said) in [
        (&empty, "does not run on nugget ("),
        (&text_file, "(exit 127: "),
    ] {
        let o = code(
            v,
            &[
                "--json",
                "host",
                "install",
                "nugget",
                "--from",
                &f.to_string_lossy(),
            ],
            1,
        );
        let j = &json_of(&o)[0];
        let e = j["error"].as_str().unwrap();
        assert!(
            e.contains("does not run on nugget") && e.contains(said),
            "{e}"
        );
        assert!(e.contains("the old file is unchanged"), "{e}");
        assert!(e.contains("was removed"), "{e}");
        assert_eq!(j["bytes"], std::fs::metadata(f).unwrap().len());
        assert_eq!(j["ok"], false);
        assert_eq!(std::fs::read(&target).unwrap(), old);
        assert!(leftovers(&inst).is_empty(), "{:?}", leftovers(&inst));
    }
    live.check();
}

/// A target path with spaces, quotes and a leading dash in its name: the
/// file goes there, is found the same the next time, and leaves nothing.
#[test]
fn a_target_path_with_spaces_quotes_and_a_dash() {
    let live = LiveGuard::new();
    let r = rig("[hosts.nugget]\nbin = \"~/a b/it's \\\"q\\\"/-as\"\n");
    let v = &r.viewer;
    let dir = r.home().join("a b/it's \"q\"");
    std::fs::create_dir_all(&dir).unwrap();
    let target = dir.join("-as");
    r.connect("nugget");
    let v1 = source(r.src.path(), "v1", &stand_in("1.0.0"));
    let v1s = v1.to_string_lossy().into_owned();
    let o = code(v, &["host", "install", "nugget", "--from", &v1s], 0);
    assert_eq!(
        out(&o),
        "nugget: installed agent-swarm 1.0.0 at ~/a b/it's \"q\"/-as (nothing was there before)\n"
    );
    assert_eq!(std::fs::read(&target).unwrap(), std::fs::read(&v1).unwrap());
    let o = code(v, &["host", "install", "nugget", "--from", &v1s], 0);
    assert!(out(&o).contains("already the same file"), "{}", out(&o));
    let v2 = source(r.src.path(), "v2", &stand_in("2.0.0"));
    let o = code(
        v,
        &["host", "install", "nugget", "--from", &v2.to_string_lossy()],
        0,
    );
    assert!(out(&o).ends_with("(was 1.0.0)\n"), "{}", out(&o));
    assert!(leftovers(&dir).is_empty(), "{:?}", leftovers(&dir));
    live.check();
}

/// An install repeated after each kind of failure ends well and leaves
/// nothing behind.
#[test]
fn an_install_repeated_after_each_kind_of_failure_ends_well() {
    let live = LiveGuard::new();
    let r = rig("[hosts.nugget]\nbin = \"~/inst/agent-swarm\"\n");
    let v = &r.viewer;
    let inst = r.home().join("inst");
    let target = inst.join("agent-swarm");
    r.connect("nugget");
    let gate = tools(&r);
    let v2 = source(r.src.path(), "v2", &stand_in("2.0.0"));
    let v2s = v2.to_string_lossy().into_owned();
    for failure in ["cat-dies", "chmod-noop", "mv-fails", "dies-before-mv"] {
        put_stand_in(&target, "1.0.0");
        switch(&gate, failure, true);
        let o = code(v, &["host", "install", "nugget", "--from", &v2s], 1);
        switch(&gate, failure, false);
        assert!(
            out(&o).contains("the old file is unchanged"),
            "{failure}: {}",
            out(&o)
        );
        let o = code(v, &["host", "install", "nugget", "--from", &v2s], 0);
        assert_eq!(
            out(&o),
            "nugget: installed agent-swarm 2.0.0 at ~/inst/agent-swarm (was 1.0.0)\n",
            "after {failure}"
        );
        assert_eq!(std::fs::read(&target).unwrap(), std::fs::read(&v2).unwrap());
        assert!(
            leftovers(&inst).is_empty(),
            "{failure}: {:?}",
            leftovers(&inst)
        );
    }
    r.fake.set_remote_path(None);
    live.check();
}

/// Asking the old file for its version runs into its own time limit here
/// (a child it left holds its output): no version, said so, and the install
/// goes on.
#[test]
fn an_old_file_whose_version_call_outlasts_its_limit_gave_no_version() {
    let live = LiveGuard::new();
    let r = rig("[hosts.nugget]\nbin = \"~/inst/agent-swarm\"\n");
    let v = &r.viewer;
    let inst = r.home().join("inst");
    let target = inst.join("agent-swarm");
    std::fs::create_dir_all(&inst).unwrap();
    // a child that holds the output for longer than the 4 s limit
    write_plain(
        &target,
        "[ \"$1\" = \"--probe\" ] && exit 0\nsleep 7 &\nexit 0\n",
    );
    r.connect("nugget");
    let v2 = source(r.src.path(), "v2", &stand_in("2.0.0"));
    let o = code(
        v,
        &["host", "install", "nugget", "--from", &v2.to_string_lossy()],
        0,
    );
    assert_eq!(
        out(&o),
        "nugget: installed agent-swarm 2.0.0 at ~/inst/agent-swarm (replaced a file that gave no \
         version)\n"
    );
    assert_eq!(std::fs::read(&target).unwrap(), std::fs::read(&v2).unwrap());
    live.check();
}

/// Two installs of the same file to one machine at the same time: both end
/// well, the target is that file, and nothing is left.
#[test]
fn two_installs_of_the_same_file_at_once_both_end_well() {
    let live = LiveGuard::new();
    let r = rig("[hosts.nugget]\nbin = \"~/inst/agent-swarm\"\n");
    let v = &r.viewer;
    let inst = r.home().join("inst");
    let target = inst.join("agent-swarm");
    put_stand_in(&target, "1.0.0");
    r.connect("nugget");
    let v2 = source(r.src.path(), "v2", &stand_in("2.0.0"));
    let v2s = v2.to_string_lossy().into_owned();
    let outs: Vec<Output> = std::thread::scope(|s| {
        let hs: Vec<_> = (0..2)
            .map(|_| s.spawn(|| v.output(&["host", "install", "nugget", "--from", &v2s])))
            .collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    });
    for o in &outs {
        assert!(o.status.success(), "{}{}", out(o), err(o));
        let text = out(o);
        assert!(
            text.starts_with("nugget: installed agent-swarm 2.0.0")
                || text.starts_with("nugget: already the same file"),
            "{text}"
        );
    }
    assert_eq!(std::fs::read(&target).unwrap(), std::fs::read(&v2).unwrap());
    assert_eq!(mode_of(&target), 0o755);
    assert!(leftovers(&inst).is_empty(), "{:?}", leftovers(&inst));
    live.check();
}

// ---------------------------------------------------------------------------
// Over the private OpenSSH server: the remote session is this machine with
// the real HOME and PATH, so `bin` is a full path in a private directory.

#[test]
fn install_and_update_over_a_real_connection() {
    let live = LiveGuard::new();
    let Some(server) = SshServer::start() else {
        return;
    };
    let remote = Env::new();
    let dir = remote.root.path().join("inst");
    std::fs::create_dir(&dir).unwrap();
    let target = dir.join("agent-swarm");
    assert!(target.is_absolute() && target.starts_with(remote.root.path()));
    // a second host whose agent-swarm is the remote installation's wrapper
    let wrapper = remote.root.path().join("home/bin/agent-swarm");
    remote_wrapper(&remote, &wrapper);
    let rt = ShortDir::new();
    let hosts = format!(
        "[hosts.probe]\nbin = {:?}\n[hosts.empty]\nssh = \"probe\"\nbin = {:?}\n",
        target.to_string_lossy(),
        remote
            .root
            .path()
            .join("none/agent-swarm")
            .to_string_lossy()
    );
    let mut viewer = Env::with_config(&format!("{}{hosts}", ssh_toml(&server.ssh_config(60))));
    viewer.runtime = rt.path().to_path_buf();
    let v = &viewer;
    let src = tempfile::tempdir().unwrap();
    let v1 = source(src.path(), "v1", &stand_in("1.0.0"));
    let v2 = source(src.path(), "v2", &stand_in("2.0.0"));

    // no connection, no terminal: no login
    code(
        v,
        &["host", "install", "probe", "--from", &v1.to_string_lossy()],
        1,
    );
    assert_eq!(server.logins(), 0);
    code(v, &["host", "connect", "probe", "--no-hold"], 0);
    let o = code(
        v,
        &["host", "install", "probe", "--from", &v1.to_string_lossy()],
        0,
    );
    assert_eq!(
        out(&o),
        format!(
            "probe: installed agent-swarm 1.0.0 at {} (nothing was there before)\n",
            target.display()
        )
    );
    assert_eq!(std::fs::read(&target).unwrap(), std::fs::read(&v1).unwrap());
    assert_eq!(mode_of(&target), 0o755);
    // the real cksum there agrees with ours: the same file is not sent
    let o = code(
        v,
        &["host", "install", "probe", "--from", &v1.to_string_lossy()],
        0,
    );
    assert!(out(&o).contains("already the same file"), "{}", out(&o));
    // a build that does not run there: the old one stays
    let broken = source(
        src.path(),
        "broken",
        "#!/bin/sh\necho 'Exec format error' >&2\nexit 126\n",
    );
    let o = code(
        v,
        &[
            "host",
            "install",
            "probe",
            "--from",
            &broken.to_string_lossy(),
        ],
        1,
    );
    assert!(
        out(&o).contains("does not run on probe") && out(&o).contains("Exec format error"),
        "{}",
        out(&o)
    );
    assert_eq!(std::fs::read(&target).unwrap(), std::fs::read(&v1).unwrap());
    assert!(leftovers(&dir).is_empty());
    // update: probe replaced, empty skipped (it shares the connection's
    // destination but has its own connection: connect it too)
    code(v, &["host", "connect", "empty", "--no-hold"], 0);
    let o = code(
        v,
        &["host", "update", "--all", "--from", &v2.to_string_lossy()],
        0,
    );
    let text = out(&o);
    assert!(
        text.contains("empty: skipped: agent-swarm is not installed there"),
        "{text}"
    );
    assert!(
        text.contains(&format!(
            "probe: installed agent-swarm 2.0.0 at {} (was 1.0.0)",
            target.display()
        )),
        "{text}"
    );
    assert_eq!(std::fs::read(&target).unwrap(), std::fs::read(&v2).unwrap());
    // a bigger file: this program, through the real connection
    let o = code(v, &["--json", "host", "install", "probe"], 0);
    let j = &json_of(&o)[0];
    assert_eq!(j["version"], env!("CARGO_PKG_VERSION"), "{j:#}");
    assert!(std::fs::read(&target).unwrap() == std::fs::read(common::BIN).unwrap());
    // the version shown by list
    let j = v.json(&["host", "list"]);
    assert_eq!(j[1]["name"], "probe");
    assert_eq!(j[1]["version"], env!("CARGO_PKG_VERSION"));
    // two logins in all: one per connection
    assert_eq!(server.logins(), 2);
    code(v, &["host", "disconnect", "--all"], 0);
    drop(server);
    live.check();
}
