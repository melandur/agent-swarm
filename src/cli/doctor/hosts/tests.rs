#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::os::unix::fs::PermissionsExt;

use super::*;
use crate::core::config::{HostConfig, SshConfig};

fn mode(p: &Path, m: u32) {
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
}

#[test]
fn the_runtime_dir_must_be_private_or_creatable() {
    let dir = tempfile::tempdir().unwrap();
    let rt = dir.path().join("rt");
    let sockets = rt.join("ssh");
    // missing, in a writable directory: fine, nothing created
    let (l, m) = runtime_dir(&rt, &sockets);
    assert_eq!(l, Level::Ok, "{m}");
    assert!(m.contains("does not exist yet"), "{m}");
    assert!(!rt.exists());
    // missing under a parent that cannot be written to
    let ro = dir.path().join("ro");
    std::fs::create_dir(&ro).unwrap();
    mode(&ro, 0o500);
    let (l, m) = runtime_dir(&ro.join("rt"), &ro.join("rt/ssh"));
    mode(&ro, 0o700);
    // (root may write anywhere)
    if util::current_uid() != 0 {
        assert_eq!(l, Level::Warn, "{m}");
        assert!(m.contains("cannot be created"), "{m}");
    }
    // private: fine; the ssh directory may be missing
    std::fs::create_dir(&rt).unwrap();
    mode(&rt, 0o700);
    let (l, m) = runtime_dir(&rt, &sockets);
    assert_eq!((l, m.ends_with("(private)")), (Level::Ok, true), "{m}");
    std::fs::create_dir(&sockets).unwrap();
    mode(&sockets, 0o700);
    assert_eq!(runtime_dir(&rt, &sockets).0, Level::Ok);
    // open to others: refused, for either of them
    mode(&sockets, 0o755);
    let (l, m) = runtime_dir(&rt, &sockets);
    assert_eq!(l, Level::Warn);
    assert!(m.contains("chmod 700") && m.contains("mode 755"), "{m}");
    mode(&sockets, 0o700);
    mode(&rt, 0o750);
    assert_eq!(runtime_dir(&rt, &sockets).0, Level::Warn);
    mode(&rt, 0o700);
    // a file in its place
    let f = dir.path().join("file");
    std::fs::write(&f, "").unwrap();
    let (l, m) = runtime_dir(&f, &f.join("ssh"));
    assert_eq!(l, Level::Warn);
    assert!(m.contains("not a directory"), "{m}");
    // a symlink of this user's to a private directory is fine
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&rt, &link).unwrap();
    assert_eq!(private_dir_problem(&link), None);
    assert_eq!(private_dir_problem(&dir.path().join("none")), None);
}

#[test]
fn ssh_version_never_connects_and_says_what_is_wrong() {
    let e = ssh_version("/nonexistent/ssh-xyz").unwrap_err();
    assert!(e.contains("not found"), "{e}");
    let dir = tempfile::tempdir().unwrap();
    let fake = dir.path().join("ssh");
    // a fake that prints its arguments, so -V is all it got
    std::fs::write(&fake, "#!/bin/sh\necho \"OpenSSH_fake args:$*\" >&2\n").unwrap();
    mode(&fake, 0o755);
    let v = loop {
        match ssh_version(&fake.to_string_lossy()) {
            // ETXTBSY while another test thread forks: try again
            Err(e) if e.contains("busy") => std::thread::sleep(Duration::from_millis(10)),
            r => break r,
        }
    };
    assert_eq!(v.unwrap(), "OpenSSH_fake args:-V");
    let bad = dir.path().join("bad");
    std::fs::write(
        &bad,
        "#!/bin/sh\necho \"no \x1b[2Jsuch option\" >&2\nexit 255\n",
    )
    .unwrap();
    mode(&bad, 0o755);
    let e = loop {
        match ssh_version(&bad.to_string_lossy()) {
            Err(e) if e.contains("busy") => std::thread::sleep(Duration::from_millis(10)),
            r => break r,
        }
    }
    .unwrap_err();
    assert!(e.contains("failed") && e.contains("such option"), "{e}");
    assert!(!e.contains('\u{1b}'), "{e}");
    // the real one, when there is one: a version line
    if util::which("ssh").is_some() {
        let v = ssh_version("ssh").unwrap();
        assert!(!v.is_empty());
    }
}

#[test]
fn a_machine_without_a_connection_is_not_connected_and_nothing_runs() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = SshConfig {
        // would fail loudly if it ran
        binary: "/nonexistent/ssh-xyz".into(),
        ..SshConfig::default()
    };
    let ssh = Ssh::new(&cfg, dir.path());
    let host = Remote::new("nugget", &HostConfig::default());
    let (l, m) = host_state(&ssh, &host);
    assert_eq!(l, Level::Info);
    assert_eq!(m, "not connected (`agent-swarm host connect nugget`)");
    // a control path too long for a socket
    let long = dir.path().join("x".repeat(100));
    let ssh = Ssh::new(&cfg, &long);
    let (l, m) = host_state(&ssh, &host);
    assert_eq!(l, Level::Warn);
    assert!(m.contains("the limit is"), "{m}");
}

#[test]
fn nothing_without_hosts() {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths {
        config_dir: dir.path().join("c"),
        data_dir: dir.path().join("d"),
        cache_dir: dir.path().join("k"),
        runtime_dir: dir.path().join("r"),
    };
    let mut n = 0;
    checks(&Config::default(), &paths, &mut |_, _, _| n += 1);
    assert_eq!(n, 0);
    // with one: ssh, runtime dir, the machine
    let mut cfg = Config::default();
    cfg.ssh.binary = "/nonexistent/ssh-xyz".into();
    cfg.hosts.insert("a".into(), HostConfig::default());
    cfg.hosts.insert("b".into(), HostConfig::default());
    let mut got: Vec<(&'static str, Level, String)> = Vec::new();
    checks(&cfg, &paths, &mut |n, l, m| got.push((n, l, m)));
    let names: Vec<&str> = got.iter().map(|g| g.0).collect();
    assert_eq!(names, ["ssh", "runtime dir", "host", "host"]);
    assert_eq!(got[0].1, Level::Warn);
    assert!(got[2].2.starts_with("a (ssh a): not connected"), "{got:?}");
    assert!(got[3].2.starts_with("b (ssh b): not connected"), "{got:?}");
    assert!(!paths.runtime_dir.exists(), "doctor creates nothing");
}

/// I10: a wrapper that leaves a process holding its pipes does not make
/// `doctor` wait for that process.
#[test]
fn ssh_version_does_not_wait_for_what_holds_its_pipes() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("pid");
    let fake = dir.path().join("ssh");
    std::fs::write(
        &fake,
        format!(
            "#!/bin/sh\necho \"OpenSSH_wrapped\" >&2\nsleep 30 &\necho $! > '{}'\nexit 0\n",
            pid_file.display()
        ),
    )
    .unwrap();
    mode(&fake, 0o755);
    let t = Instant::now();
    let v = loop {
        match ssh_version(&fake.to_string_lossy()) {
            Err(e) if e.contains("busy") => std::thread::sleep(Duration::from_millis(10)),
            r => break r,
        }
    };
    let took = t.elapsed();
    // end the leftover sleep by its pid before anything can fail
    let pid = std::fs::read_to_string(&pid_file).unwrap_or_default();
    let pid = pid.trim();
    if !pid.is_empty() {
        let _ = Command::new("kill").args(["-KILL", pid]).status();
    }
    assert!(took < Duration::from_secs(4), "{took:?}");
    assert_eq!(v.unwrap(), "OpenSSH_wrapped");
}

/// `ssh_version` of `binary`, again while another test thread's fork holds
/// the freshly written script open for writing (ETXTBSY).
fn version_of(binary: &Path, timeout: Duration) -> Result<String, String> {
    loop {
        match ssh_version_within(&binary.to_string_lossy(), timeout) {
            Err(e) if e.contains("busy") => std::thread::sleep(Duration::from_millis(10)),
            r => break r,
        }
    }
}

fn script(dir: &Path, name: &str, body: &str) -> std::path::PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, format!("#!/bin/sh\n{body}")).unwrap();
    mode(&p, 0o755);
    p
}

#[test]
fn an_ssh_that_cannot_be_run_is_named_with_the_reason() {
    let dir = tempfile::tempdir().unwrap();
    // a directory, and a file without the execute bit: not "not found"
    let e = version_of(dir.path(), SSH_VERSION_TIMEOUT).unwrap_err();
    assert!(
        e.starts_with(&format!("running '{} -V': ", dir.path().display())),
        "{e}"
    );
    let plain = dir.path().join("plain");
    std::fs::write(&plain, "#!/bin/sh\necho OpenSSH\n").unwrap();
    mode(&plain, 0o644);
    let e = version_of(&plain, SSH_VERSION_TIMEOUT).unwrap_err();
    assert!(
        e.contains("running '") && e.contains("ermission denied"),
        "{e}"
    );
    assert!(!e.contains("not found"), "{e}");
}

#[test]
fn an_ssh_that_prints_nothing_or_rubbish_is_not_taken_for_a_version() {
    let dir = tempfile::tempdir().unwrap();
    // nothing at all, with success: no version (and no ": " for an empty line)
    let silent = script(dir.path(), "silent", "exit 0\n");
    let e = version_of(&silent, SSH_VERSION_TIMEOUT).unwrap_err();
    assert!(e.ends_with("-V' failed (exit status: 0)"), "{e}");
    // only blank lines: the same
    let blank = script(dir.path(), "blank", "printf '\\n  \\n\\t\\n'\n");
    let e = version_of(&blank, SSH_VERSION_TIMEOUT).unwrap_err();
    assert!(e.ends_with("failed (exit status: 0)"), "{e}");
    // rubbish: its first line, without what would move the cursor
    let rubbish = script(
        dir.path(),
        "rubbish",
        "printf '\\n\\033[2J\\033]0;title\\007junk\\377\\nsecond\\n'\n",
    );
    let v = version_of(&rubbish, SSH_VERSION_TIMEOUT).unwrap();
    assert!(v.contains("junk") && !v.contains("second"), "{v:?}");
    assert!(!v.contains('\u{1b}') && !v.contains('\u{7}'), "{v:?}");
    // stderr comes first (OpenSSH prints its version there)
    let both = script(dir.path(), "both", "echo out-line\necho OpenSSH_9.9 >&2\n");
    assert_eq!(
        version_of(&both, SSH_VERSION_TIMEOUT).unwrap(),
        "OpenSSH_9.9"
    );
    // endless output: kept short, read to its end
    let flood = script(
        dir.path(),
        "flood",
        "echo OpenSSH_flood >&2\nhead -c 1048576 /dev/zero | tr '\\0' x\n",
    );
    assert_eq!(
        version_of(&flood, SSH_VERSION_TIMEOUT).unwrap(),
        "OpenSSH_flood"
    );
}

#[test]
fn a_slow_ssh_is_killed_at_its_time_limit() {
    let dir = tempfile::tempdir().unwrap();
    let pid_file = dir.path().join("pid");
    // `exec`: the killed process is the one that holds the pipes
    let slow = script(
        dir.path(),
        "slow",
        &format!("echo $$ > '{}'\nexec sleep 30\n", pid_file.display()),
    );
    let t = Instant::now();
    let e = version_of(&slow, Duration::from_millis(300)).unwrap_err();
    let took = t.elapsed();
    assert!(e.contains("-V' did not answer within"), "{e}");
    assert!(e.ends_with("(killed)"), "{e}");
    assert!(took < Duration::from_secs(10), "{took:?}");
    assert!(took >= Duration::from_millis(300), "{took:?}");
    let pid = std::fs::read_to_string(&pid_file).unwrap();
    let pid: i32 = pid.trim().parse().unwrap();
    // killed and reaped: nothing of it is left
    assert!(
        !Path::new(&format!("/proc/{pid}")).exists(),
        "the slow ssh {pid} still runs"
    );
}

#[test]
fn the_socket_directory_must_be_creatable_in_a_private_runtime_dir() {
    // (root may write anywhere)
    if util::current_uid() == 0 {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let rt = dir.path().join("rt");
    std::fs::create_dir(&rt).unwrap();
    // private, but this user cannot create the ssh directory in it
    mode(&rt, 0o500);
    let (l, m) = runtime_dir(&rt, &rt.join("ssh"));
    mode(&rt, 0o700);
    assert_eq!(l, Level::Warn, "{m}");
    assert!(m.contains("ssh cannot be created"), "{m}");
    assert!(m.contains("AGENT_SWARM_RUNTIME_DIR"), "{m}");
    // several missing levels: the nearest existing parent decides
    let deep = dir.path().join("a/b/c");
    let (l, m) = runtime_dir(&deep, &deep.join("ssh"));
    assert_eq!(l, Level::Ok, "{m}");
    assert!(!dir.path().join("a").exists(), "nothing created");
    // ... and a file on the way is not a directory to write to
    std::fs::write(dir.path().join("f"), "").unwrap();
    let under_file = dir.path().join("f/rt");
    let (l, m) = runtime_dir(&under_file, &under_file.join("ssh"));
    assert_eq!(l, Level::Warn, "{m}");
    assert!(m.contains("is not a directory you can write to"), "{m}");
}

#[test]
fn a_dangling_link_as_runtime_dir_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let link = dir.path().join("rt");
    std::os::unix::fs::symlink(dir.path().join("gone"), &link).unwrap();
    let p = private_dir_problem(&link).unwrap();
    assert!(p.starts_with(&link.display().to_string()), "{p}");
    assert!(p.contains("No such file"), "{p}");
    let (l, m) = runtime_dir(&link, &link.join("ssh"));
    assert_eq!((l, m), (Level::Warn, p));
}

/// A control socket file is there, so the check runs ssh; an ssh that
/// cannot run is a warning about the check, not "not connected".
#[test]
fn a_check_that_cannot_run_is_a_warning_about_the_check() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = SshConfig {
        binary: "/nonexistent/ssh-xyz".into(),
        ..SshConfig::default()
    };
    let ssh = Ssh::new(&cfg, dir.path());
    // (a control socket is looked at only in a private runtime dir)
    mode(dir.path(), 0o700);
    std::fs::create_dir(ssh.socket_dir()).unwrap();
    mode(&ssh.socket_dir(), 0o700);
    let host = Remote::new("nugget", &HostConfig::default());
    std::fs::write(ssh.control_path(&host).unwrap(), "").unwrap();
    let (l, m) = host_state(&ssh, &host);
    assert_eq!(l, Level::Warn, "{m}");
    assert!(m.starts_with("checking the connection: "), "{m}");
    assert!(m.contains("/nonexistent/ssh-xyz"), "{m}");
    assert!(!m.contains("not connected"), "{m}");
}

/// A socket that refuses (its ssh was killed) is a dead socket, with its
/// path; one whose file vanished meanwhile is not connected.
#[test]
fn a_dead_control_socket_is_named() {
    let dir = tempfile::tempdir().unwrap();
    let fake = script(
        dir.path(),
        "ssh",
        "case \"$*\" in *' -O check '*) ;; *) exit 254 ;; esac\n\
         echo \"Control socket connect(x): Connection refused\" >&2; exit 255\n",
    );
    let cfg = SshConfig {
        binary: fake.to_string_lossy().into_owned(),
        ..SshConfig::default()
    };
    let rt = dir.path().join("rt");
    let ssh = Ssh::new(&cfg, &rt);
    std::fs::create_dir_all(ssh.socket_dir()).unwrap();
    mode(&rt, 0o700);
    mode(&ssh.socket_dir(), 0o700);
    let host = Remote::new("nugget", &HostConfig::default());
    let cp = ssh.control_path(&host).unwrap();
    std::fs::write(&cp, "").unwrap();
    let (l, m) = loop {
        match host_state(&ssh, &host) {
            (_, m) if m.contains("busy") => std::thread::sleep(Duration::from_millis(10)),
            r => break r,
        }
    };
    assert_eq!(l, Level::Warn, "{m}");
    assert!(m.starts_with("a dead control socket ("), "{m}");
    assert!(m.contains(&cp.display().to_string()), "{m}");
}
