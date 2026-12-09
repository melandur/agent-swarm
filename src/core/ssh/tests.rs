//! Argument lists, quoting, paths, error classification, the timeout and
//! the connect lock. Nothing here starts a real ssh or contacts a machine
//! (the private SSH server tests are in `tests/ssh_server.rs`).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use proptest::prelude::*;

use super::*;

fn host() -> Remote {
    Remote {
        name: "nugget".into(),
        dest: "me@nugget.lan".into(),
        bin: "agent-swarm".into(),
    }
}

fn ssh_with(binary: &str, runtime: &Path, args: &[&str]) -> Ssh {
    Ssh::new(
        &SshConfig {
            binary: binary.into(),
            args: args.iter().map(|s| s.to_string()).collect(),
            command_timeout_ms: 10_000,
            connect_timeout_ms: 60_000,
            idle_exit_s: 60,
            channel: true,
        },
        runtime,
    )
}

fn strs(v: &[String]) -> Vec<&str> {
    v.iter().map(String::as_str).collect()
}

/// A private runtime dir directly under /tmp (short: socket paths).
fn short_dir() -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let d = tempfile::Builder::new()
        .prefix("as-u")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    d
}

/// Write an executable `sh` script and wait until it can be run: right
/// after writing, `exec` can fail with ETXTBSY while another test thread
/// forks with the file still open for writing (as `write_script` of
/// `tests/common/ssh.rs` does). Every script answers `--probe` (exit 0).
fn write_script(path: &Path, text: &str) {
    use std::os::unix::fs::PermissionsExt;
    let body = text
        .strip_prefix("#!/bin/sh\n")
        .unwrap_or_else(|| panic!("not an sh script: {text}"));
    let text = format!("#!/bin/sh\n[ \"$1\" = \"--probe\" ] && exit 0\n{body}");
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    for _ in 0..200 {
        match std::process::Command::new(path)
            .arg("--probe")
            .stdin(std::process::Stdio::null())
            .output()
        {
            Ok(o) if o.status.success() => return,
            Ok(o) => panic!("probe of {} failed: {o:?}", path.display()),
            Err(e) if e.raw_os_error() == Some(26) => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => panic!("probe of {}: {e}", path.display()),
        }
    }
    panic!("could not execute {}", path.display());
}

// ----- argument lists ------------------------------------------------------------

#[test]
fn argument_lists_put_the_guard_first_and_the_destination_last() {
    let rt = Path::new("/run/u/agent-swarm");
    let s = ssh_with("ssh", rt, &["-F", "/x/cfg"]);
    let h = host();
    let cp = s.control_path(&h).unwrap();
    assert_eq!(cp, PathBuf::from("/run/u/agent-swarm/ssh/nugget.sock"));
    // `LogLevel=INFO` first wherever stderr is read (a `LogLevel QUIET` in
    // the user's ssh config would hide the texts matched)
    assert_eq!(
        strs(&s.control_args(&h, &cp, "check")),
        [
            "-o",
            "ClearAllForwardings=yes",
            "-o",
            "ForwardAgent=no",
            "-o",
            "ForwardX11=no",
            "-o",
            "LogLevel=INFO",
            "-o",
            "ControlPath=/run/u/agent-swarm/ssh/nugget.sock",
            "-o",
            "ControlMaster=no",
            "-o",
            "ProxyCommand=false",
            "-o",
            "BatchMode=yes",
            "-F",
            "/x/cfg",
            "-O",
            "check",
            "--",
            "me@nugget.lan"
        ]
    );
    assert_eq!(
        strs(&s.control_args(&h, &cp, "exit"))[18..20],
        ["-O", "exit"]
    );
    assert_eq!(
        strs(&s.connect_args(&h, &cp, false)),
        [
            "-o",
            "ClearAllForwardings=yes",
            "-o",
            "ForwardAgent=no",
            "-o",
            "ForwardX11=no",
            "-o",
            "LogLevel=INFO",
            "-o",
            "RemoteCommand=none",
            "-o",
            "ControlMaster=yes",
            "-o",
            "ControlPersist=60",
            "-o",
            "ControlPath=/run/u/agent-swarm/ssh/nugget.sock",
            "-o",
            "BatchMode=yes",
            "-F",
            "/x/cfg",
            "-o",
            "ConnectTimeout=10",
            "-o",
            "ServerAliveInterval=15",
            "-o",
            "ServerAliveCountMax=3",
            "-N",
            "--",
            "me@nugget.lan"
        ]
    );
    // interactive: the person sees ssh's own messages at their own level
    let interactive = s.connect_args(&h, &cp, true);
    assert!(!interactive.iter().any(|a| a.contains("BatchMode")));
    assert!(!interactive.iter().any(|a| a.contains("LogLevel")));
    assert!(interactive.iter().any(|a| a == "RemoteCommand=none"));
    assert!(!interactive.iter().any(|a| a == "-f"), "never -f");
    assert_eq!(
        strs(&s.guarded_args(&h, &cp, "agent-swarm list", false)),
        [
            "-o",
            "ClearAllForwardings=yes",
            "-o",
            "ForwardAgent=no",
            "-o",
            "ForwardX11=no",
            "-o",
            "LogLevel=INFO",
            "-o",
            "RemoteCommand=none",
            "-o",
            "ControlPath=/run/u/agent-swarm/ssh/nugget.sock",
            "-o",
            "ControlMaster=no",
            "-o",
            "ProxyCommand=false",
            "-o",
            "BatchMode=yes",
            "-F",
            "/x/cfg",
            "-T",
            "--",
            "me@nugget.lan",
            "agent-swarm list"
        ]
    );
    let tty = s.guarded_args(&h, &cp, "x", true);
    assert_eq!(strs(&tty)[18..20], ["-o", "EscapeChar=none"]);
    assert_eq!(strs(&tty)[22], "-tt");
    assert_eq!(
        strs(&s.direct_args(&h, "x", true)),
        [
            "-o",
            "ClearAllForwardings=yes",
            "-o",
            "ForwardAgent=no",
            "-o",
            "ForwardX11=no",
            "-o",
            "RemoteCommand=none",
            "-o",
            "ControlMaster=no",
            "-o",
            "ControlPath=none",
            "-o",
            "EscapeChar=none",
            "-F",
            "/x/cfg",
            "-o",
            "ConnectTimeout=10",
            "-o",
            "ServerAliveInterval=15",
            "-o",
            "ServerAliveCountMax=3",
            "-tt",
            "--",
            "me@nugget.lan",
            "x"
        ]
    );
    // no [ssh] args
    let bare = ssh_with("ssh", rt, &[]);
    assert_eq!(bare.control_args(&h, &cp, "check").len(), 20);
}

/// `-O check` and `-O exit` carry the guard before the user's arguments:
/// with `ControlMaster yes` (or `ask`) ssh ignores the control socket for
/// a `-O` command and logs in by itself, so a `ControlMaster` of the
/// user's must never be the first one ssh sees, and a login it would start
/// anyway is stopped by `ProxyCommand=false` and `BatchMode=yes`.
#[test]
fn control_commands_put_the_guard_before_the_users_arguments() {
    let rt = Path::new("/run/u/agent-swarm");
    let h = host();
    for user in [
        &["-o", "ControlMaster=yes"][..],
        &["-o", "ControlMaster=ask", "-o", "ProxyCommand=nc %h %p"],
        &["-oControlMaster=yes", "-oBatchMode=no"],
        &[],
    ] {
        let s = ssh_with("ssh", rt, user);
        let cp = s.control_path(&h).unwrap();
        for op in ["check", "exit"] {
            let a = s.control_args(&h, &cp, op);
            let a = strs(&a);
            let user_at = a.len() - 4 - user.len();
            assert_eq!(a[user_at..a.len() - 4], *user, "{a:?}");
            assert_eq!(
                a[..user_at],
                [
                    "-o",
                    "ClearAllForwardings=yes",
                    "-o",
                    "ForwardAgent=no",
                    "-o",
                    "ForwardX11=no",
                    "-o",
                    "LogLevel=INFO",
                    "-o",
                    "ControlPath=/run/u/agent-swarm/ssh/nugget.sock",
                    "-o",
                    "ControlMaster=no",
                    "-o",
                    "ProxyCommand=false",
                    "-o",
                    "BatchMode=yes",
                ],
                "{a:?}"
            );
            assert_eq!(a[a.len() - 4..], ["-O", op, "--", "me@nugget.lan"]);
        }
    }
}

#[test]
fn binary_tilde_is_expanded() {
    let s = ssh_with("~/bin/ssh", Path::new("/r"), &[]);
    if let Some(home) = util::home_dir() {
        assert_eq!(s.binary(), home.join("bin/ssh").to_string_lossy());
    }
    assert_eq!(ssh_with(" ssh ", Path::new("/r"), &[]).binary(), "ssh");
}

#[test]
fn remote_from_config_uses_the_name_as_destination_by_default() {
    let cfg = Config::parse("[hosts.a]\n[hosts.b]\nssh = \"me@b\"\nbin = \"~/x\"\n").unwrap();
    let a = Remote::from_config(&cfg, "a").unwrap();
    assert_eq!((a.dest.as_str(), a.bin.as_str()), ("a", "agent-swarm"));
    let b = Remote::from_config(&cfg, "b").unwrap();
    assert_eq!((b.dest.as_str(), b.bin.as_str()), ("me@b", "~/x"));
    assert!(Remote::from_config(&cfg, "c").is_none());
}

// ----- the remote command line ---------------------------------------------------

#[test]
fn remote_command_quotes_every_word_and_expands_home() {
    let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert_eq!(
        remote_command("agent-swarm", &a(&["list", "--json"])),
        "agent-swarm list --json"
    );
    assert_eq!(
        remote_command("~/.local/bin/agent-swarm", &a(&["api", "snapshot"])),
        "\"$HOME\"/.local/bin/agent-swarm api snapshot"
    );
    assert_eq!(remote_command("~/my bin/a", &[]), "\"$HOME\"/'my bin/a'");
    assert_eq!(remote_command("~", &[]), "\"$HOME\"");
    // only `~/` is ours to expand: `~user` stays literal
    assert_eq!(remote_command("~me/a", &[]), "'~me/a'");
    assert_eq!(
        remote_command("/opt/a b/agent-swarm", &a(&["--group", "", "it's"])),
        "'/opt/a b/agent-swarm' --group '' 'it'\\''s'"
    );
    // a program word the shell would read as an assignment or a keyword is
    // quoted (`x=y/agent-swarm api` would run `api`); arguments stay plain
    assert_eq!(
        remote_command("x=y/agent-swarm", &a(&["api", "a=b"])),
        "'x=y/agent-swarm' api a=b"
    );
    for kw in ["time", "if", "exec", "command", "noglob", "end"] {
        assert_eq!(remote_command(kw, &a(&["x"])), format!("'{kw}' x"));
    }
    assert_eq!(remote_command("timer", &[]), "timer");
    // run by sh: the quoted word is the program, not an assignment
    let o = std::process::Command::new("sh")
        .arg("-c")
        .arg(remote_command("x=y", &a(&["echo", "ran"])))
        .output()
        .unwrap();
    assert!(!o.status.success(), "{o:?}");
    assert!(o.stdout.is_empty(), "{o:?}");
}

/// Quoting that reads the same in POSIX shells and in fish: runs of
/// ordinary characters in single quotes, `'` and `\` outside them.
#[test]
fn remote_quote_is_valid_in_posix_shells_and_fish() {
    for (word, want) in [
        ("", "''"),
        ("list", "list"),
        ("--json", "--json"),
        ("a b", "'a b'"),
        ("it's", "'it'\\''s'"),
        ("a\\", "'a'\\\\"),
        ("a\\\\b", "'a'\\\\\\\\'b'"),
        ("\\", "\\\\"),
        ("'", "\\'"),
        ("''", "\\'\\'"),
        ("\\'x", "\\\\\\''x'"),
        ("%self", "'%self'"),
        ("$HOME", "'$HOME'"),
        ("~/x", "'~/x'"),
    ] {
        assert_eq!(remote_quote(word), want, "{word:?}");
    }
    // a backslash at the end of a quoted run would end it in fish
    assert_eq!(
        remote_command("agent-swarm", &["a\\".to_string()]),
        "agent-swarm 'a'\\\\"
    );
    assert_eq!(
        remote_command("~/my\\bin/a", &[]),
        "\"$HOME\"/'my'\\\\'bin/a'"
    );
}

/// The words of a command line as `sh` sees them (printf `%s\0`).
fn words_in_sh(args: &[String]) -> Vec<String> {
    // a first word, so printf always gets one argument per `%s`
    let all: Vec<String> = ["%s\\0".to_string(), "first".to_string()]
        .into_iter()
        .chain(args.iter().cloned())
        .collect();
    let line = remote_command("printf", &all);
    let out = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(&line)
        .env("HOME", "/nonexistent-home")
        .output()
        .unwrap();
    assert!(out.status.success(), "{line}: {out:?}");
    let mut v: Vec<String> = String::from_utf8(out.stdout)
        .unwrap()
        .split('\0')
        .map(str::to_string)
        .collect();
    v.pop(); // after the last NUL
    assert_eq!(v.remove(0), "first");
    v
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

    /// Whatever the arguments (quotes, `$`, `*`, newlines, unicode, empty),
    /// the remote shell hands them to the program unchanged.
    #[test]
    fn remote_words_survive_the_shell(args in proptest::collection::vec("[^\\x00]{0,12}", 0..6)) {
        prop_assert_eq!(words_in_sh(&args), args);
    }

    /// The same with words made mostly of what quoting has to get right:
    /// backslashes, both quotes, `$`, blanks.
    #[test]
    fn remote_words_with_backslashes_and_quotes_survive_the_shell(
        args in proptest::collection::vec("[\\\\'\" $a ~%\n]{0,10}", 0..6)
    ) {
        prop_assert_eq!(words_in_sh(&args), args);
    }
}

/// The same round trip through fish, when it is installed (skipped
/// otherwise): fish reads `\\` and `\'` inside single quotes as escapes.
#[test]
fn remote_words_survive_fish_when_installed() {
    let Some(fish) = std::env::var_os("PATH").and_then(|p| {
        std::env::split_paths(&p)
            .map(|d| d.join("fish"))
            .find(|f| f.is_file())
    }) else {
        eprintln!("skipping: fish is not installed");
        return;
    };
    let words: Vec<String> = [
        "a\\", "a\\\\b", "it's", "\\'", "", "x y", "$HOME", "q\"q", "~/x",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let all: Vec<String> = ["%s\\0".to_string(), "first".to_string()]
        .into_iter()
        .chain(words.iter().cloned())
        .collect();
    // `env`: the external printf, not fish's builtin
    let all: Vec<String> = std::iter::once("printf".to_string()).chain(all).collect();
    let line = remote_command("env", &all);
    let out = std::process::Command::new(fish)
        .args(["--no-config", "-c", &line])
        .output()
        .unwrap();
    assert!(out.status.success(), "{line}: {out:?}");
    let mut v: Vec<String> = String::from_utf8(out.stdout)
        .unwrap()
        .split('\0')
        .map(str::to_string)
        .collect();
    v.pop();
    assert_eq!(v.remove(0), "first");
    assert_eq!(v, words);
}

#[test]
fn tilde_program_runs_from_the_remote_home() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("bin")).unwrap();
    write_script(&dir.path().join("bin/prog"), "#!/bin/sh\necho \"ran $1\"\n");
    let line = remote_command("~/bin/prog", &["a b".to_string()]);
    for _ in 0..50 {
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(&line)
            .env("HOME", dir.path())
            .output()
            .unwrap();
        if out.status.code() == Some(126) {
            std::thread::sleep(Duration::from_millis(20)); // ETXTBSY
            continue;
        }
        assert_eq!(String::from_utf8_lossy(&out.stdout), "ran a b\n");
        return;
    }
    panic!("could not run the script");
}

// ----- paths -------------------------------------------------------------------------

#[test]
fn control_path_length_limit() {
    let h = host(); // "nugget.sock" = 11 bytes, "/ssh/" = 5
    let fits = "/".to_string() + &"r".repeat(MAX_CONTROL_PATH - 11 - 5 - 1);
    let s = ssh_with("ssh", Path::new(&fits), &[]);
    let cp = s.control_path(&h).unwrap();
    assert_eq!(cp.as_os_str().len(), MAX_CONTROL_PATH);
    let long = format!("{fits}r");
    let e = ssh_with("ssh", Path::new(&long), &[])
        .control_path(&h)
        .unwrap_err()
        .to_string();
    assert!(e.contains("91 bytes") && e.contains("limit is 90"), "{e}");
    assert!(e.contains("AGENT_SWARM_RUNTIME_DIR"), "{e}");
    // every operation reports it, before running anything
    let s = ssh_with("/nonexistent/ssh", Path::new(&long), &[]);
    assert!(matches!(s.check(&h), Err(SshError::Runtime(_))));
    assert!(matches!(s.connect(&h, false), Err(SshError::Runtime(_))));
    assert!(matches!(
        s.run(&h, &[], None, None),
        Err(SshError::Runtime(_))
    ));
    assert!(matches!(s.disconnect(&h), Err(SshError::Runtime(_))));
    assert!(!s.connected(&h));
}

#[test]
fn runtime_dirs_are_created_private_and_others_refused() {
    use std::os::unix::fs::PermissionsExt;
    let root = short_dir();
    let rt = root.path().join("a/b");
    ensure_private_dir(&rt).unwrap();
    let mode = std::fs::metadata(&rt).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o700);
    ensure_private_dir(&rt).unwrap(); // again: fine
    // open to others: refused, never changed
    std::fs::set_permissions(&rt, std::fs::Permissions::from_mode(0o755)).unwrap();
    let e = ensure_private_dir(&rt).unwrap_err().to_string();
    assert!(e.contains("mode 755") && e.contains("0700"), "{e}");
    assert_eq!(
        std::fs::metadata(&rt).unwrap().permissions().mode() & 0o777,
        0o755
    );
    std::fs::set_permissions(&rt, std::fs::Permissions::from_mode(0o710)).unwrap();
    assert!(ensure_private_dir(&rt).is_err());
    // a file
    let f = root.path().join("file");
    std::fs::write(&f, "").unwrap();
    assert!(
        ensure_private_dir(&f)
            .unwrap_err()
            .to_string()
            .contains("not a directory")
    );
    // owned by someone else (root's /)
    if util::current_uid() != 0 {
        let e = ensure_private_dir(Path::new("/")).unwrap_err().to_string();
        assert!(e.contains("owned by you"), "{e}");
    }
    // connect refuses such a runtime dir before running ssh
    std::fs::set_permissions(&rt, std::fs::Permissions::from_mode(0o755)).unwrap();
    let s = ssh_with("/nonexistent/ssh", &rt, &[]);
    assert!(matches!(
        s.connect(&host(), false),
        Err(SshError::Runtime(_))
    ));
}

// ----- errors ------------------------------------------------------------------------

fn out(code: i32, stderr: &str) -> Output {
    Output {
        stdout: String::new(),
        stderr: stderr.into(),
        code: Some(code),
    }
}

#[test]
fn ssh_failures_are_classified_from_real_texts() {
    let h = host();
    let c = |code: i32, e: &str| classify(&h, &out(code, e));
    // texts recorded from OpenSSH 10.6p1
    assert!(matches!(
        c(255, "me@127.0.0.1: Permission denied (publickey)."),
        Some(SshError::AuthFailed { .. })
    ));
    assert!(matches!(
        c(
            255,
            "No ED25519 host key is known for [127.0.0.1]:50027 and you have requested strict checking.\nHost key verification failed."
        ),
        Some(SshError::HostKey { .. })
    ));
    match c(
        255,
        "ssh: connect to host 127.0.0.1 port 1: Connection refused",
    ) {
        Some(SshError::Unreachable { detail, .. }) => {
            assert_eq!(
                detail,
                "connect to host 127.0.0.1 port 1: Connection refused"
            );
        }
        other => panic!("{other:?}"),
    }
    for text in [
        "ssh: Could not resolve hostname no-such-host.invalid: Name or service not known",
        "ssh: connect to host 10.0.0.1 port 22: Connection timed out",
        "ssh: connect to host 10.0.0.1 port 22: No route to host",
        "ssh: connect to host 10.0.0.1 port 22: Network is unreachable",
    ] {
        assert!(
            matches!(c(255, text), Some(SshError::Unreachable { .. })),
            "{text}"
        );
    }
    // the guard stopped a client: with no socket file, and with a stale one
    assert!(matches!(
        c(255, "Connection closed by UNKNOWN port 65535"),
        Some(SshError::NotConnected(n)) if n == "nugget"
    ));
    assert!(matches!(
        c(
            255,
            "Control socket connect(/r/ssh/nugget.sock): Connection refused\nConnection closed by UNKNOWN port 65535"
        ),
        Some(SshError::NotConnected(_))
    ));
    // a stale socket line alone is not "the machine refused"
    assert!(
        c(
            255,
            "Control socket connect(/r/ssh/nugget.sock): Connection refused"
        )
        .is_none()
    );
    assert!(matches!(
        c(
            255,
            "unix_listener: path \"/r/x.sock.abc\" too long for Unix domain socket"
        ),
        Some(SshError::Runtime(_))
    ));
    // not ssh's own failure: the remote command's exit status
    assert!(c(1, "Permission denied").is_none());
    assert!(c(127, "bash: line 1: agent-swarm: command not found").is_none());
    assert!(c(255, "").is_none());
    assert!(c(255, "something else").is_none());
}

/// Every text ssh gives when it cannot reach the machine (OpenSSH 10.6p1;
/// with the lines a real run adds around it) is `Unreachable`, with ssh's
/// line as the detail. Literal texts: no network (the one test that makes
/// ssh connect to a closed port is `ssh_server::a_closed_port_is_unreachable`,
/// run by hand).
#[test]
fn every_unreachable_text_is_classified_without_a_network() {
    let h = host();
    for (stderr, detail) in [
        (
            "ssh: connect to host 127.0.0.1 port 41234: Connection refused",
            "connect to host 127.0.0.1 port 41234: Connection refused",
        ),
        (
            "ssh: connect to host ::1 port 22: Connection refused",
            "connect to host ::1 port 22: Connection refused",
        ),
        (
            "ssh: connect to host 192.0.2.1 port 22: Connection timed out",
            "connect to host 192.0.2.1 port 22: Connection timed out",
        ),
        (
            "Connection timed out during banner exchange\nConnection to 192.0.2.1 port 22 timed out",
            "Connection timed out during banner exchange",
        ),
        (
            "ssh: connect to host 192.0.2.1 port 22: No route to host",
            "connect to host 192.0.2.1 port 22: No route to host",
        ),
        (
            "ssh: connect to host 2001:db8::1 port 22: Network is unreachable",
            "connect to host 2001:db8::1 port 22: Network is unreachable",
        ),
        (
            "ssh: Could not resolve hostname nugget.invalid: Name or service not known",
            "Could not resolve hostname nugget.invalid: Name or service not known",
        ),
        (
            "ssh: Could not resolve hostname nugget: Temporary failure in name resolution",
            "Could not resolve hostname nugget: Temporary failure in name resolution",
        ),
        // a stale socket line first (an opener after a killed connection)
        (
            "Control socket connect(/r/ssh/nugget.sock): Connection refused\n\
             ssh: connect to host 127.0.0.1 port 41234: Connection refused",
            "connect to host 127.0.0.1 port 41234: Connection refused",
        ),
    ] {
        match classify(&h, &out(255, stderr)) {
            Some(e @ SshError::Unreachable { .. }) => {
                assert_eq!(e.to_string(), format!("nugget is unreachable: {detail}"));
            }
            other => panic!("{stderr:?}: {other:?}"),
        }
        // the remote command's own exit status: not ssh's failure
        assert!(classify(&h, &out(1, stderr)).is_none(), "{stderr:?}");
    }
}

/// `connect` to a machine ssh cannot reach: `Unreachable` (ssh's texts,
/// from a script that prints them as ssh does), and nothing is left in the
/// socket dir but the lock file.
#[test]
fn a_connect_that_cannot_reach_the_machine_is_unreachable_and_leaves_nothing() {
    for text in [
        "ssh: connect to host 127.0.0.1 port 41234: Connection refused",
        "ssh: connect to host 192.0.2.1 port 22: Connection timed out",
        "ssh: connect to host 192.0.2.1 port 22: No route to host",
        "ssh: Could not resolve hostname nugget.invalid: Name or service not known",
    ] {
        let rt = short_dir();
        let fake = rt.path().join("fake-ssh");
        write_script(&fake, &format!("#!/bin/sh\necho '{text}' >&2\nexit 255\n"));
        let s = ssh_with(&fake.to_string_lossy(), rt.path(), &[]);
        let h = host();
        let r = retry_busy(|| s.connect(&h, false));
        match &r {
            Err(SshError::Unreachable { host, detail }) => {
                assert_eq!(host, "nugget");
                assert_eq!(Some(detail.as_str()), text.strip_prefix("ssh: "));
            }
            other => panic!("{text}: {other:?}"),
        }
        let files: Vec<String> = std::fs::read_dir(s.socket_dir())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(files, ["nugget.lock"], "{text}");
    }
}

#[test]
fn error_messages_say_what_to_do() {
    let msg = |e: SshError| e.to_string();
    assert!(
        msg(SshError::NotConnected("nugget".into())).contains("agent-swarm host connect nugget")
    );
    assert!(
        msg(SshError::HostKey {
            host: "nugget".into(),
            dest: "me@nb".into()
        })
        .contains("run `ssh me@nb` once to accept its host key")
    );
    assert!(
        msg(SshError::RemoteMissing {
            host: "nugget".into(),
            bin: "agent-swarm".into()
        })
        .contains("[hosts.nugget] bin")
    );
    assert!(
        msg(SshError::OtherProto {
            host: "nugget".into(),
            proto: 2,
            ours: 1
        })
        .contains("nugget runs another agent-swarm version (snapshot format 2")
    );
}

#[test]
fn master_pid_is_read_from_check() {
    assert_eq!(
        parse_master_pid("Master running (pid=1112629)"),
        Some(1_112_629)
    );
    assert_eq!(parse_master_pid("Master running (pid=)"), None);
    assert_eq!(parse_master_pid(""), None);
    assert_eq!(parse_master_pid("(pid=12"), None);
}

// ----- running ---------------------------------------------------------------------

#[test]
fn without_a_socket_nothing_runs() {
    // A binary that does not exist proves ssh is never started.
    let rt = short_dir();
    let s = ssh_with("/nonexistent/ssh", rt.path(), &[]);
    let h = host();
    assert_eq!(s.check(&h).unwrap(), Check::Closed);
    assert!(!s.connected(&h));
    assert!(matches!(
        s.run(&h, &["list".into()], None, None),
        Err(SshError::NotConnected(n)) if n == "nugget"
    ));
    assert!(!s.disconnect(&h).unwrap());
    assert_eq!(s.master_pid(&h), None);
    // with a socket file the binary is needed
    ensure_private_dir(&s.socket_dir()).unwrap();
    std::fs::write(s.control_path(&h).unwrap(), "").unwrap();
    assert!(matches!(s.check(&h), Err(SshError::NotFound(_))));
    assert!(matches!(
        s.run(&h, &[], None, None),
        Err(SshError::NotFound(b)) if b == "/nonexistent/ssh"
    ));
}

/// `try_run` says whether the ssh client was started: never without a
/// socket file, a usable control path or the ssh program (nothing was
/// sent); always once it ran, also when it then lost the connection (the
/// same `NotConnected`, but the command may have reached the machine).
/// `run` returns the same errors as before.
#[test]
fn try_run_says_whether_the_client_was_started() {
    let h = host();
    let rt = short_dir();
    let s = ssh_with("/nonexistent/ssh", rt.path(), &[]);
    let e = s.try_run(&h, &["list".into()], None, None).unwrap_err();
    assert!(!e.started);
    assert!(
        matches!(e.error, SshError::NotConnected(ref n) if n == "nugget"),
        "{e:?}"
    );
    assert!(matches!(
        s.run(&h, &["list".into()], None, None),
        Err(SshError::NotConnected(_))
    ));
    // the ssh program is missing
    ensure_private_dir(&s.socket_dir()).unwrap();
    std::fs::write(s.control_path(&h).unwrap(), "").unwrap();
    let e = s.try_run_line(&h, "true", None, None).unwrap_err();
    assert!(!e.started);
    assert!(matches!(e.error, SshError::NotFound(_)), "{e:?}");
    // a control path that cannot be used
    let long = format!("/tmp/{}", "r".repeat(MAX_CONTROL_PATH));
    let e = ssh_with("/nonexistent/ssh", Path::new(&long), &[])
        .try_run(&h, &[], None, None)
        .unwrap_err();
    assert!(!e.started);
    assert!(matches!(e.error, SshError::Runtime(_)), "{e:?}");

    // started, then the connection went (the guard's line, no socket after)
    let rt = short_dir();
    let fake = rt.path().join("fake-ssh");
    let s = ssh_with(&fake.to_string_lossy(), rt.path(), &[]);
    ensure_private_dir(&s.socket_dir()).unwrap();
    let cp = s.control_path(&h).unwrap();
    write_script(
        &fake,
        &format!(
            "#!/bin/sh\ncase \"$*\" in *'-O check'*) exit 255 ;; esac\nrm -f '{}'\n\
             echo '{GUARD_STOPPED}' >&2; exit 255\n",
            cp.display()
        ),
    );
    let mut e = None;
    for _ in 0..100 {
        std::fs::write(&cp, "").unwrap();
        match s.try_run(&h, &["list".into()], None, None) {
            Err(RunError {
                error: SshError::Spawn(ref x),
                ..
            }) if x.raw_os_error() == Some(26) => {
                std::thread::sleep(Duration::from_millis(20));
            }
            r => {
                e = Some(r.unwrap_err());
                break;
            }
        }
    }
    let e = e.expect("could not run the script");
    assert!(e.started);
    assert!(
        matches!(e.error, SshError::NotConnected(ref n) if n == "nugget"),
        "{e:?}"
    );
    assert!(!cp.exists());
}

/// Retry while a freshly written script cannot be executed yet (ETXTBSY:
/// another test thread forked while it was open for writing).
fn retry_busy<T>(mut f: impl FnMut() -> Result<T, SshError>) -> Result<T, SshError> {
    for _ in 0..100 {
        match f() {
            Err(SshError::Spawn(e)) if e.raw_os_error() == Some(26) => {
                std::thread::sleep(Duration::from_millis(20));
            }
            r => return r,
        }
    }
    panic!("could not run the script");
}

#[test]
fn a_hanging_ssh_is_killed_by_the_timeout() {
    let rt = short_dir();
    let fake = rt.path().join("fake-ssh");
    write_script(&fake, "#!/bin/sh\nexec sleep 30\n");
    let s = ssh_with(&fake.to_string_lossy(), rt.path(), &[]);
    let h = host();
    ensure_private_dir(&s.socket_dir()).unwrap();
    std::fs::write(s.control_path(&h).unwrap(), "").unwrap();
    let start = Instant::now();
    let r = retry_busy(|| s.run(&h, &[], None, Some(Duration::from_millis(300))));
    assert!(
        matches!(
            r,
            Err(SshError::Timeout {
                op: "run",
                ms: 300,
                ..
            })
        ),
        "{r:?}"
    );
    assert!(start.elapsed() < Duration::from_secs(5));
    // the check has its own short timeout, and a check that timed out
    // stops a connect (the socket is not removed)
    let s = Ssh::new(
        &SshConfig {
            binary: fake.to_string_lossy().into_owned(),
            command_timeout_ms: 300,
            ..SshConfig::default()
        },
        rt.path(),
    );
    let r = retry_busy(|| s.connect(&h, false));
    assert!(
        matches!(r, Err(SshError::Timeout { op: "check", .. })),
        "{r:?}"
    );
    assert!(s.control_path(&h).unwrap().exists());
}

#[test]
fn output_stdin_and_exit_status_pass_through() {
    let rt = short_dir();
    let fake = rt.path().join("fake-ssh");
    // the last argument is the command line; run it like a remote shell
    // (`-O check`: the connection is open)
    write_script(
        &fake,
        "#!/bin/sh\ncase \"$*\" in *'-O check'*) echo 'Master running (pid=1)' >&2; exit 0 ;; esac\n\
         for a; do last=$a; done\nexec /bin/sh -c \"$last\"\n",
    );
    let s = ssh_with(&fake.to_string_lossy(), rt.path(), &[]);
    let h = host();
    ensure_private_dir(&s.socket_dir()).unwrap();
    std::fs::write(s.control_path(&h).unwrap(), "").unwrap();
    let r = retry_busy(|| {
        s.run_line(
            &h,
            "read x; echo \"got $x\"; echo oops >&2; exit 3",
            Some(b"hello\n"),
            None,
        )
    })
    .unwrap();
    assert_eq!(r.stdout, "got hello\n");
    assert_eq!(r.stderr, "oops");
    assert_eq!(r.code, Some(3));
    // 255 from the remote command with an unknown text stays an output
    let r = s
        .run_line(&h, "echo odd >&2; exit 255", None, None)
        .unwrap();
    assert_eq!(r.code, Some(255));
    // a large output is read whole
    let r = s
        .run_line(&h, "head -c 300000 /dev/zero | tr '\\0' x", None, None)
        .unwrap();
    assert_eq!(r.stdout.len(), 300_000);
    // a program that leaves a child holding the pipes still returns
    let start = Instant::now();
    let r = s
        .run_line(&h, "(sleep 3 &) ; echo quick", None, None)
        .unwrap();
    assert_eq!(r.stdout, "quick\n");
    assert!(
        start.elapsed() < Duration::from_millis(2_800),
        "{:?}",
        start.elapsed()
    );
}

// ----- the connect lock -------------------------------------------------------------

#[test]
fn the_connect_lock_waits_until_its_deadline_and_is_free_once_dropped() {
    let rt = short_dir();
    let p = rt.path().join("h.lock");
    let soon = || Instant::now() + Duration::from_secs(2);
    let l = acquire_lock(&p, soon()).unwrap();
    // held: a second taker waits until its deadline, then times out
    let start = Instant::now();
    let r = acquire_lock(&p, start + Duration::from_millis(300));
    assert!(matches!(r, Err(LockError::Timeout)), "{r:?}");
    let waited = start.elapsed();
    assert!(
        waited >= Duration::from_millis(300) && waited < Duration::from_secs(3),
        "{waited:?}"
    );
    // dropped: free at once. (Not a deadline of "now": another test
    // thread's child can hold a copy of the descriptor between its fork
    // and its exec, which closes it.)
    drop(l);
    let start = Instant::now();
    let l = acquire_lock(&p, soon()).unwrap();
    assert!(
        start.elapsed() < Duration::from_millis(500),
        "{:?}",
        start.elapsed()
    );
    drop(l);
    // the file stays (removing it would let two holders lock two files)
    assert!(p.exists());
    drop(acquire_lock(&p, soon()).unwrap());
    // a directory that does not exist is an i/o error, not a wait
    assert!(matches!(
        acquire_lock(&rt.path().join("no/such/x.lock"), Instant::now()),
        Err(LockError::Io(_))
    ));
}

/// A lock file left by an older version (pid and start time in it) or by a
/// crashed one is no obstacle: only a live holder is.
#[test]
fn a_leftover_lock_file_is_free_at_once() {
    let rt = short_dir();
    let p = rt.path().join("h.lock");
    let soon = || Instant::now() + Duration::from_secs(2);
    std::fs::write(&p, format!("{} 1", std::process::id())).unwrap();
    let start = Instant::now();
    drop(acquire_lock(&p, soon()).unwrap());
    std::fs::write(&p, "").unwrap();
    drop(acquire_lock(&p, soon()).unwrap());
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "{:?}",
        start.elapsed()
    );
}

/// The holder is another process that is killed: the kernel releases its
/// lock at once. (`flock(1)` takes the lock on a descriptor of `sh`, which
/// then becomes `sleep` and keeps it.)
#[test]
fn a_lock_whose_holder_was_killed_is_free_at_once() {
    if std::process::Command::new("flock")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("skipping: no flock(1)");
        return;
    }
    let rt = short_dir();
    let p = rt.path().join("h.lock");
    let mut holder = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg("exec 9>>\"$1\" && flock -x -n 9 && echo held && exec sleep 30")
        .arg("sh")
        .arg(&p)
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    {
        use std::io::BufRead;
        let out = holder.stdout.take().unwrap();
        std::io::BufReader::new(out).read_line(&mut line).unwrap();
    }
    assert_eq!(line.trim(), "held");
    assert!(matches!(
        acquire_lock(&p, Instant::now() + Duration::from_millis(100)),
        Err(LockError::Timeout)
    ));
    holder.kill().unwrap();
    holder.wait().unwrap();
    let start = Instant::now();
    drop(acquire_lock(&p, Instant::now() + Duration::from_secs(2)).unwrap());
    assert!(
        start.elapsed() < Duration::from_millis(500),
        "{:?}",
        start.elapsed()
    );
}

/// A process started while the lock is held (the ssh opener) does not
/// inherit it: dropping the lock frees it although that child still runs.
#[test]
fn a_child_started_under_the_lock_does_not_hold_it() {
    let rt = short_dir();
    let p = rt.path().join("h.lock");
    let l = acquire_lock(&p, Instant::now() + Duration::from_secs(2)).unwrap();
    let mut child = std::process::Command::new("sleep")
        .arg("30")
        .spawn()
        .unwrap();
    drop(l);
    // (2 s: see the_connect_lock_waits_until_its_deadline_and_is_free_once_dropped)
    let r = acquire_lock(&p, Instant::now() + Duration::from_secs(2));
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(r.is_ok(), "{r:?}");
}

#[test]
fn the_connect_lock_excludes_concurrent_holders() {
    let rt = short_dir();
    let p = Arc::new(rt.path().join("h.lock"));
    let inside = Arc::new(AtomicBool::new(false));
    let entered = Arc::new(AtomicUsize::new(0));
    let threads: Vec<_> = (0..8)
        .map(|_| {
            let (p, inside, entered) = (p.clone(), inside.clone(), entered.clone());
            std::thread::spawn(move || {
                for _ in 0..20 {
                    let l = acquire_lock(&p, Instant::now() + Duration::from_secs(20)).unwrap();
                    assert!(!inside.swap(true, Ordering::SeqCst), "two holders at once");
                    std::thread::sleep(Duration::from_micros(200));
                    inside.store(false, Ordering::SeqCst);
                    entered.fetch_add(1, Ordering::SeqCst);
                    drop(l);
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    assert_eq!(entered.load(Ordering::SeqCst), 160);
}

#[test]
fn a_stale_socket_is_removed_only_by_the_lock_holder() {
    let rt = short_dir();
    let fake = rt.path().join("fake-ssh");
    // every check: the socket file is there, nothing listens on it
    write_script(
        &fake,
        "#!/bin/sh\necho 'Control socket connect(x): Connection refused' >&2\nexit 255\n",
    );
    let s = ssh_with(&fake.to_string_lossy(), rt.path(), &[]);
    let h = host();
    ensure_private_dir(&s.socket_dir()).unwrap();
    let cp = s.control_path(&h).unwrap();
    std::fs::write(&cp, "").unwrap();
    assert_eq!(retry_busy(|| s.check(&h)).unwrap(), Check::Stale);
    assert!(!s.connected(&h));
    // a connect in progress holds the lock: disconnect leaves the file to it
    let held = acquire_lock(
        &s.socket_dir().join("nugget.lock"),
        Instant::now() + Duration::from_secs(1),
    )
    .unwrap();
    assert!(!s.disconnect(&h).unwrap());
    assert!(cp.exists());
    drop(held);
    assert!(!s.disconnect(&h).unwrap());
    assert!(!cp.exists());
}

// ----- review fixes ----------------------------------------------------------------

/// A guarded call that ssh ends with 255 and no text it explains (a
/// `LogLevel QUIET` in the user's config hides the guard's line) is
/// `NotConnected` when the connection is not open; with an open one it is
/// the remote command's own 255.
#[test]
fn a_silent_255_without_an_open_connection_is_not_connected() {
    let rt = short_dir();
    let fake = rt.path().join("fake-ssh");
    // `-O check`: a stale socket; anything else: 255 without a word,
    // unless the switch file says the connection is open
    write_script(
        &fake,
        &format!(
            "#!/bin/sh\nopen={open}\ncase \"$*\" in\n  *'-O check'*)\n    \
             [ -e \"$open\" ] && {{ echo 'Master running (pid=1)' >&2; exit 0; }}\n    \
             echo 'Control socket connect(x): Connection refused' >&2; exit 255 ;;\nesac\nexit 255\n",
            open = rt.path().join("open").display()
        ),
    );
    let s = ssh_with(&fake.to_string_lossy(), rt.path(), &[]);
    let h = host();
    ensure_private_dir(&s.socket_dir()).unwrap();
    std::fs::write(s.control_path(&h).unwrap(), "").unwrap();
    let r = retry_busy(|| s.run(&h, &["list".into()], None, None));
    assert!(
        matches!(&r, Err(SshError::NotConnected(n)) if n == "nugget"),
        "{r:?}"
    );
    std::fs::write(rt.path().join("open"), "").unwrap();
    let r = s.run(&h, &["list".into()], None, None).unwrap();
    assert_eq!(r.code, Some(255));
}

#[test]
fn a_control_path_ssh_would_misread_is_refused() {
    let h = host();
    for bad in [
        "/tmp/a b",
        "/tmp/a\tb",
        "/tmp/50%",
        "/tmp/%h",
        "/tmp/a\"b",
        "/tmp/a'b",
        "/tmp/a\\b",
        "/tmp/a\u{1}b",
    ] {
        let s = ssh_with("/nonexistent/ssh", Path::new(bad), &[]);
        let e = s.control_path(&h).unwrap_err().to_string();
        assert!(
            e.contains(&format!("{}/ssh/nugget.sock", bad.escape_debug()))
                || e.contains(&format!("{bad}/ssh/nugget.sock")),
            "{bad:?}: {e}"
        );
        assert!(e.contains("AGENT_SWARM_RUNTIME_DIR"), "{e}");
        assert!(matches!(s.connect(&h, false), Err(SshError::Runtime(_))));
        assert!(matches!(s.check(&h), Err(SshError::Runtime(_))));
    }
    // ordinary characters are fine
    let s = ssh_with("ssh", Path::new("/tmp/a-b_c.d+e@f,g=h:i"), &[]);
    assert!(s.control_path(&h).is_ok());
}

/// ssh expands `${VAR}` in a ControlPath (and fails on a variable that is
/// not set), so a `$` in it is refused like a `%`: ssh would bind another
/// path than the one this program looks at.
#[test]
fn a_dollar_in_the_control_path_is_refused_like_a_percent() {
    let h = host();
    for bad in ["/tmp/x${AS_PROBE_DIR}", "/tmp/a$b", "/tmp/$", "/tmp/${}"] {
        let cp = PathBuf::from(format!("{bad}/ssh/nugget.sock"));
        let e = control_path_fits(&cp).unwrap_err().to_string();
        assert!(e.contains("$"), "{bad}: {e}");
        assert!(e.contains(&format!("{bad}/ssh/nugget.sock")), "{bad}: {e}");
        assert!(e.contains("AGENT_SWARM_RUNTIME_DIR"), "{e}");
        // every operation on such a runtime dir says so, before running
        // anything (the binary does not exist)
        let s = ssh_with("/nonexistent/ssh", Path::new(bad), &[]);
        assert!(matches!(s.control_path(&h), Err(SshError::Runtime(_))));
        assert!(matches!(s.check(&h), Err(SshError::Runtime(_))));
        assert!(matches!(s.connect(&h, false), Err(SshError::Runtime(_))));
        assert!(matches!(s.disconnect(&h), Err(SshError::Runtime(_))));
        let e = s.try_run(&h, &[], None, None).unwrap_err();
        assert!(
            !e.started && matches!(e.error, SshError::Runtime(_)),
            "{e:?}"
        );
        assert!(!Path::new(bad).exists(), "nothing was created");
    }
    // the characters accepted before stay accepted
    for good in [
        "/tmp/a-b_c.d+e@f,g=h:i",
        "/tmp/x~y#z!(1)[2]{3}&;|<>^*?",
        "/tmp/ümlaut-日本",
    ] {
        let cp = PathBuf::from(format!("{good}/ssh/nugget.sock"));
        assert!(control_path_fits(&cp).is_ok(), "{good}");
    }
}

/// A symlink in the runtime dir's place that belongs to somebody else is
/// refused (looked at before following it). `/bin` is root's symlink on
/// merged-/usr systems; skipped where it is not a symlink.
#[test]
fn a_runtime_dir_that_is_someone_elses_symlink_is_refused() {
    let root = short_dir();
    // a symlink of our own is followed as before
    let real = root.path().join("real");
    ensure_private_dir(&real).unwrap();
    let link = root.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    ensure_private_dir(&link).unwrap();
    if util::current_uid() == 0 {
        return;
    }
    let Some(theirs) = ["/bin", "/sbin", "/lib", "/lib64"]
        .into_iter()
        .map(Path::new)
        .find(|p| {
            std::fs::symlink_metadata(p)
                .is_ok_and(|m| m.file_type().is_symlink() && m.uid() != util::current_uid())
        })
    else {
        eprintln!("skipping: no symlink owned by another user found");
        return;
    };
    let e = ensure_private_dir(theirs).unwrap_err().to_string();
    assert!(e.contains("symbolic link"), "{e}");
}

/// The opener's error file is created new: a link planted at its name is
/// never followed (the file it points to stays as it was).
#[test]
fn the_openers_error_file_never_follows_a_planted_link() {
    let rt = short_dir();
    let fake = rt.path().join("fake-ssh");
    write_script(
        &fake,
        "#!/bin/sh\necho 'me@x: Permission denied (publickey).' >&2\nexit 255\n",
    );
    let s = ssh_with(&fake.to_string_lossy(), rt.path(), &[]);
    let h = host();
    ensure_private_dir(&s.socket_dir()).unwrap();
    let victim = rt.path().join("victim");
    std::fs::write(&victim, "keep me\n").unwrap();
    std::os::unix::fs::symlink(&victim, s.socket_dir().join("nugget.err")).unwrap();
    let r = retry_busy(|| s.connect(&h, false));
    assert!(matches!(r, Err(SshError::AuthFailed { .. })), "{r:?}");
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep me\n");
}

/// Output beyond the limit stops the call: the child is killed and the
/// call fails, on either stream.
#[test]
fn endless_output_is_cut_off_at_the_limit() {
    let rt = short_dir();
    let fake = rt.path().join("fake-ssh");
    write_script(
        &fake,
        "#!/bin/sh\nfor a; do last=$a; done\nexec /bin/sh -c \"$last\"\n",
    );
    let s = ssh_with(&fake.to_string_lossy(), rt.path(), &[]);
    let h = host();
    ensure_private_dir(&s.socket_dir()).unwrap();
    std::fs::write(s.control_path(&h).unwrap(), "").unwrap();
    for (line, stream) in [
        ("exec cat /dev/zero", "stdout"),
        ("exec cat /dev/zero >&2", "stderr"),
    ] {
        let start = Instant::now();
        let r = retry_busy(|| s.run_line(&h, line, None, Some(Duration::from_secs(20))));
        match r {
            Err(SshError::Protocol { detail, .. }) => {
                assert!(
                    detail.contains(stream) && detail.contains("32 MiB"),
                    "{detail}"
                );
            }
            other => panic!("{line}: {:?}", other.map(|o| o.stdout.len())),
        }
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "{:?}",
            start.elapsed()
        );
    }
    // just under the limit is read whole
    let r = s
        .run_line(
            &h,
            "head -c 33554432 /dev/zero",
            None,
            Some(Duration::from_secs(20)),
        )
        .unwrap();
    assert_eq!(r.stdout.len(), 32 << 20);
}

/// A client that has exited is not a timeout when the deadline passes while
/// something else still holds its pipes: its output is returned.
#[test]
fn a_finished_call_is_not_a_timeout_when_a_pipe_stays_open() {
    let rt = short_dir();
    let fake = rt.path().join("fake-ssh");
    write_script(
        &fake,
        "#!/bin/sh\nfor a; do last=$a; done\nexec /bin/sh -c \"$last\"\n",
    );
    let s = ssh_with(&fake.to_string_lossy(), rt.path(), &[]);
    let h = host();
    ensure_private_dir(&s.socket_dir()).unwrap();
    std::fs::write(s.control_path(&h).unwrap(), "").unwrap();
    // the deadline (200 ms) comes before the pipe grace (500 ms) ends; on
    // a loaded machine the client itself may not finish within 200 ms, so
    // a timeout is tried again a few times
    let mut r = None;
    for _ in 0..5 {
        match s.run_line(
            &h,
            "(sleep 3 &) ; echo quick",
            None,
            Some(Duration::from_millis(200)),
        ) {
            Err(SshError::Timeout { .. }) => continue,
            other => {
                r = Some(other);
                break;
            }
        }
    }
    let r = r.expect("timed out every time").unwrap();
    assert_eq!((r.stdout.as_str(), r.code), ("quick\n", Some(0)));
}

/// `foreground_command` over an open connection: the guard, without
/// `LogLevel` (nobody reads its stderr: the person's own level applies).
#[test]
fn the_foreground_guard_keeps_the_users_log_level() {
    let rt = short_dir();
    let fake = rt.path().join("fake-ssh");
    write_script(
        &fake,
        "#!/bin/sh\necho 'Master running (pid=1)' >&2\nexit 0\n",
    );
    let s = ssh_with(&fake.to_string_lossy(), rt.path(), &[]);
    let h = host();
    ensure_private_dir(&s.socket_dir()).unwrap();
    std::fs::write(s.control_path(&h).unwrap(), "").unwrap();
    let cmd = retry_busy(|| s.foreground_command(&h, "x", true)).unwrap();
    let args: Vec<String> = cmd
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert!(!args.iter().any(|a| a.contains("LogLevel")), "{args:?}");
    for want in [
        "RemoteCommand=none",
        "ControlMaster=no",
        "ProxyCommand=false",
        "-tt",
    ] {
        assert!(args.iter().any(|a| a == want), "{want}: {args:?}");
    }
}

#[test]
fn a_check_killed_by_a_signal_is_run_once_more() {
    let rt = short_dir();
    let fake = rt.path().join("fake-ssh");
    // `-O check`: the first call of a round dies of a signal (the
    // terminal's Ctrl-C reaches the whole foreground process group);
    // `always`: every call does. SIGKILL, not SIGINT: a test run started
    // with SIGINT ignored (a background job of a non-interactive shell)
    // passes that on, and `kill -INT $$` would then do nothing.
    write_script(
        &fake,
        &format!(
            "#!/bin/sh\nd={d}\necho x >> \"$d/calls\"\n\
             if [ -e \"$d/always\" ] || [ ! -e \"$d/first\" ]; then : > \"$d/first\"; kill -KILL $$; sleep 5; fi\n\
             echo 'Master running (pid=1)' >&2; exit 0\n",
            d = rt.path().display()
        ),
    );
    let s = ssh_with(&fake.to_string_lossy(), rt.path(), &[]);
    let h = host();
    ensure_private_dir(&s.socket_dir()).unwrap();
    std::fs::write(s.control_path(&h).unwrap(), "").unwrap();
    let calls = || {
        std::fs::read_to_string(rt.path().join("calls"))
            .unwrap_or_default()
            .lines()
            .count()
    };
    let r = retry_busy(|| s.check(&h));
    assert_eq!(r.unwrap(), Check::Open);
    assert_eq!(calls(), 2);
    // once more only: a check that keeps dying is an error, not `Closed`
    std::fs::write(rt.path().join("always"), "").unwrap();
    let r = s.check(&h);
    assert!(
        matches!(r, Err(SshError::Failed { code: None, .. })),
        "{r:?}"
    );
    assert_eq!(calls(), 4);
}

/// Text that would act on the terminal it is printed to: a title change, a
/// screen clear, a C1 control, a bell.
const HOSTILE: &str = "\u{1b}]0;pwned\u{7}\u{1b}[2J\u{9b}31m\r\u{8}bad\tthing\nsecond line";

fn assert_harmless(e: &SshError) {
    let text = e.to_string();
    assert!(
        !text
            .chars()
            .any(|c| c.is_control() && c != '\n' && c != '\t'),
        "{e:?} displays {text:?}"
    );
    assert!(
        text.chars().count() <= 2_200,
        "{} chars",
        text.chars().count()
    );
}

#[test]
fn ssh_errors_built_from_hostile_output_show_no_control_characters() {
    let h = host();
    let mut built: Vec<SshError> = Vec::new();
    for prefix in [
        "ssh: connect to host x port 22: Connection refused ",
        "ssh: Could not resolve hostname x: ",
        "x: Network is unreachable ",
    ] {
        built.push(classify(&h, &out(255, &format!("{prefix}{HOSTILE}"))).unwrap());
    }
    built.push(
        classify(
            &h,
            &out(
                255,
                &format!("unix_listener: path {HOSTILE} too long for Unix domain socket"),
            ),
        )
        .unwrap(),
    );
    built.push(failed(&h, &out(1, HOSTILE)));
    built.push(failed(&h, &out(255, &HOSTILE.repeat(500))));
    // what `api snapshot` answers
    let answer = |code: i32, stdout: &str, stderr: &str| Output {
        stdout: stdout.into(),
        stderr: stderr.into(),
        code: Some(code),
    };
    for o in [
        answer(1, "", HOSTILE),
        answer(0, HOSTILE, ""),
        answer(0, &HOSTILE.repeat(500), ""),
        answer(
            0,
            &format!(
                "@agent-swarm-api@ {}",
                serde_json::json!({"proto": 1, "all_groups": HOSTILE})
            ),
            "",
        ),
        answer(0, &format!("@agent-swarm-api@ {HOSTILE}"), ""),
    ] {
        if let Err(e) = crate::core::api::parse_answer(&h, &o) {
            built.push(e);
        }
    }
    assert!(built.len() >= 10, "{built:?}");
    for e in &built {
        assert_harmless(e);
    }
    // newline and tab stay; the rest is shown, not acted on
    let e = failed(&h, &out(1, "a\tb\nc\u{1b}[1md"));
    assert_eq!(
        e.to_string(),
        "ssh to nugget failed (exit Some(1)): a\tb\nc\\u{1b}[1md"
    );
    // cut to 2,000 characters
    let e = failed(&h, &out(1, &"x".repeat(5_000)));
    let SshError::Failed { stderr, .. } = &e else {
        panic!("{e:?}")
    };
    assert_eq!(stderr.chars().count(), 2_001, "2,000 and an ellipsis");
    assert!(stderr.ends_with('…'));
}

// ----- review fixes, round 3 ---------------------------------------------------------

/// R1: an error of the connection check is returned as it is: not "not
/// connected" (without a terminal) and never a direct login (at one).
#[test]
fn a_failing_check_is_not_taken_for_a_closed_connection() {
    let rt = short_dir();
    let s = ssh_with("/nonexistent/ssh", rt.path(), &[]);
    let h = host();
    ensure_private_dir(&s.socket_dir()).unwrap();
    std::fs::write(s.control_path(&h).unwrap(), "").unwrap();
    let r = s.foreground_command(&h, "x", true);
    assert!(
        matches!(&r, Err(SshError::NotFound(b)) if b == "/nonexistent/ssh"),
        "{:?}",
        r.map(|c| format!("{c:?}"))
    );
}

/// R2: an interactive opener that reaches the deadline gets SIGTERM first,
/// so an ssh waiting at a passphrase prompt can turn echo back on.
#[test]
fn an_interactive_connect_that_times_out_is_asked_to_end_first() {
    let rt = short_dir();
    let fake = rt.path().join("fake-ssh");
    // `& wait`: a shell runs a trap only after a foreground child ended
    write_script(
        &fake,
        &format!(
            "#!/bin/sh\nd={d}\n\
             trap 'echo term > \"$d/sig\"; kill $! 2>/dev/null; exit 1' TERM\n\
             sleep 30 &\nwait\n",
            d = rt.path().display()
        ),
    );
    let s = Ssh::new(
        &SshConfig {
            binary: fake.to_string_lossy().into_owned(),
            connect_timeout_ms: 600,
            ..SshConfig::default()
        },
        rt.path(),
    );
    let h = host();
    let start = Instant::now();
    let r = s.connect(&h, true);
    assert!(
        matches!(r, Err(SshError::Timeout { op: "connect", .. })),
        "{r:?}"
    );
    assert!(
        rt.path().join("sig").exists(),
        "the opener was killed without SIGTERM"
    );
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "{:?}",
        start.elapsed()
    );
}

/// R2: one that ignores SIGTERM is killed after a second.
#[test]
fn an_interactive_opener_that_ignores_sigterm_is_killed() {
    let rt = short_dir();
    let fake = rt.path().join("fake-ssh");
    write_script(
        &fake,
        &format!(
            "#!/bin/sh\nd={d}\ntrap 'echo term >> \"$d/sig\"' TERM\n\
             while :; do sleep 0.05; done\n",
            d = rt.path().display()
        ),
    );
    let s = Ssh::new(
        &SshConfig {
            binary: fake.to_string_lossy().into_owned(),
            connect_timeout_ms: 500,
            ..SshConfig::default()
        },
        rt.path(),
    );
    let start = Instant::now();
    let r = s.connect(&host(), true);
    assert!(
        matches!(r, Err(SshError::Timeout { op: "connect", .. })),
        "{r:?}"
    );
    let took = start.elapsed();
    assert!(
        took >= Duration::from_millis(1_400) && took < Duration::from_secs(5),
        "{took:?}"
    );
    assert!(rt.path().join("sig").exists());
}

/// R3: a session the machine refuses over an open connection (its
/// `MaxSessions` is used up) is not "not connected".
#[test]
fn a_session_refused_over_an_open_connection_is_its_own_error() {
    let rt = short_dir();
    let fake = rt.path().join("fake-ssh");
    // texts recorded from OpenSSH 10.6p1 (MaxSessions reached); with the
    // switch `other`: the guard's line alone, connection open all the same
    write_script(
        &fake,
        &format!(
            "#!/bin/sh\ncase \"$*\" in *'-O check'*) echo 'Master running (pid=1)' >&2; exit 0 ;; esac\n\
             if [ -e {other} ]; then echo 'Connection closed by UNKNOWN port 65535' >&2; exit 255; fi\n\
             echo 'mux_client_request_session: session request failed: Session open refused by peer' >&2\n\
             echo 'Connection closed by UNKNOWN port 65535' >&2\nexit 255\n",
            other = rt.path().join("other").display()
        ),
    );
    let s = ssh_with(&fake.to_string_lossy(), rt.path(), &[]);
    let h = host();
    ensure_private_dir(&s.socket_dir()).unwrap();
    std::fs::write(s.control_path(&h).unwrap(), "").unwrap();
    let r = s.run(&h, &["list".into()], None, None);
    match &r {
        Err(e @ SshError::SessionRefused { host }) => {
            assert_eq!(host, "nugget");
            let m = e.to_string();
            assert!(m.contains("MaxSessions") && m.contains("attach"), "{m}");
            assert!(!m.contains("host connect"), "{m}");
        }
        other => panic!("{other:?}"),
    }
    std::fs::write(rt.path().join("other"), "").unwrap();
    let r = s.run(&h, &["list".into()], None, None);
    assert!(
        matches!(&r, Err(SshError::Failed { code: Some(255), stderr, .. })
            if stderr.contains("Connection closed by UNKNOWN port 65535")),
        "{r:?}"
    );
}

/// R4: zsh rewrites a leading `=word` into the path of the command `word`.
#[test]
fn a_word_starting_with_equals_is_quoted() {
    assert_eq!(remote_quote("=foo"), "'=foo'");
    assert_eq!(remote_quote("=="), "'=='");
    assert_eq!(remote_quote("="), "'='");
    assert_eq!(remote_quote("--opt=x"), "--opt=x");
    assert_eq!(remote_quote("a=b"), "a=b");
}

/// R4: the same through zsh, when it is installed (skipped otherwise).
#[test]
fn remote_words_starting_with_equals_survive_zsh_when_installed() {
    let Some(zsh) = std::env::var_os("PATH").and_then(|p| {
        std::env::split_paths(&p)
            .map(|d| d.join("zsh"))
            .find(|f| f.is_file())
    }) else {
        eprintln!("skipping: zsh is not installed");
        return;
    };
    let words: Vec<String> = ["=sh", "==", "=", "=nonexistent-agent-swarm-cmd", "a=b"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let all: Vec<String> = ["printf", "%s\\0", "first"]
        .iter()
        .map(|s| s.to_string())
        .chain(words.iter().cloned())
        .collect();
    let line = remote_command("command", &all);
    let out = std::process::Command::new(zsh)
        .args(["-f", "-c", &line])
        .output()
        .unwrap();
    assert!(out.status.success(), "{line}: {out:?}");
    let mut v: Vec<String> = String::from_utf8(out.stdout)
        .unwrap()
        .split('\0')
        .map(str::to_string)
        .collect();
    v.pop();
    assert_eq!(v.remove(0), "first");
    assert_eq!(v, words);
}

/// R6: the pinned options come first on every call, before `[ssh] args`:
/// no port forwards of the user's ssh config on our connections, and no
/// escape character where a person types into a terminal.
#[test]
fn every_call_clears_forwards_first_and_terminals_have_no_escape_character() {
    let rt = Path::new("/r");
    let s = ssh_with("ssh", rt, &["-F", "/x/cfg", "-o", "EscapeChar=~"]);
    let h = host();
    let cp = s.control_path(&h).unwrap();
    let lists = [
        ("check", s.control_args(&h, &cp, "check"), false),
        ("exit", s.control_args(&h, &cp, "exit"), false),
        ("connect", s.connect_args(&h, &cp, false), false),
        ("connect -i", s.connect_args(&h, &cp, true), false),
        ("run", s.guarded_args(&h, &cp, "x", false), false),
        ("run -tt", s.guarded_args(&h, &cp, "x", true), true),
        ("fg", s.guarded_args_quiet(&h, &cp, "x", false), false),
        ("fg -tt", s.guarded_args_quiet(&h, &cp, "x", true), true),
        ("direct", s.direct_args(&h, "x", false), false),
        ("direct -tt", s.direct_args(&h, "x", true), true),
    ];
    for (what, a, tty) in lists {
        let a = strs(&a);
        assert_eq!(
            a[..6],
            [
                "-o",
                "ClearAllForwardings=yes",
                "-o",
                "ForwardAgent=no",
                "-o",
                "ForwardX11=no"
            ],
            "{what}: {a:?}"
        );
        let user = a.iter().position(|w| *w == "-F").unwrap();
        let esc = a.iter().position(|w| *w == "EscapeChar=none");
        if tty {
            let esc = esc.unwrap_or_else(|| panic!("{what}: {a:?}"));
            assert!(esc < user, "{what}: {a:?}");
            assert_eq!(a[esc - 1], "-o");
        } else {
            assert!(esc.is_none(), "{what}: {a:?}");
        }
        // everything of ours that is an option comes before `[ssh] args`
        for (i, w) in a.iter().enumerate() {
            if [
                "ClearAllForwardings=yes",
                "ForwardAgent=no",
                "ForwardX11=no",
                "LogLevel=INFO",
                "RemoteCommand=none",
            ]
            .contains(w)
            {
                assert!(i < user, "{what}: {a:?}");
            }
        }
    }
}

// ----- one login at a time across processes (H6), cancel (H3, H4), stale sockets (H11)

/// A fake ssh that logs its arguments to `<dir>/calls`: `-O check` says
/// open while the control path exists; the opener makes it.
fn logging_fake(dir: &Path, cps: &[PathBuf]) -> PathBuf {
    let fake = dir.join("fake-ssh");
    let calls = dir.join("calls");
    let mut checks = String::new();
    for cp in cps {
        let cp = cp.to_string_lossy();
        checks.push_str(&format!(
            "case \"$*\" in *'ControlPath={cp} '*) cp='{cp}' ;; esac\n"
        ));
    }
    write_script(
        &fake,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{calls}'\n{checks}\
             case \"$*\" in\n\
             *'-O check'*) if [ -f \"$cp\" ]; then echo 'Master running (pid=1)' >&2; exit 0; fi\n\
             echo \"Control socket connect($cp): No such file or directory\" >&2; exit 255 ;;\n\
             *ControlMaster=yes*) echo open > \"$cp\"; exit 0 ;;\n\
             esac\nexit 1\n",
            calls = calls.display()
        ),
    );
    fake
}

fn openers(dir: &Path) -> Vec<String> {
    std::fs::read_to_string(dir.join("calls"))
        .unwrap_or_default()
        .lines()
        .filter(|l| l.contains("ControlMaster=yes"))
        .map(str::to_string)
        .collect()
}

/// H6: while another process has a login running (it holds
/// `<runtime>/connect.lock`), a connect opens nothing; it goes on once that
/// lock is free.
#[test]
fn a_login_waits_while_another_process_has_one_running() {
    let rt = short_dir();
    let probe = ssh_with("ssh", rt.path(), &[]);
    let h = host();
    let fake = logging_fake(rt.path(), &[probe.control_path(&h).unwrap()]);
    let s = ssh_with(&fake.to_string_lossy(), rt.path(), &[]);
    ensure_private_dir(&s.socket_dir()).unwrap();
    let held = acquire_lock(
        &rt.path().join(LOGIN_LOCK),
        Instant::now() + Duration::from_secs(2),
    )
    .unwrap();
    let (s2, h2) = (s.clone(), h.clone());
    let t = std::thread::spawn(move || retry_busy(|| s2.connect(&h2, false)));
    std::thread::sleep(Duration::from_millis(700));
    assert!(
        openers(rt.path()).is_empty(),
        "an opener while another login runs: {:?}",
        openers(rt.path())
    );
    drop(held);
    let r = t.join().unwrap();
    assert!(matches!(r, Ok(Connected::Opened)), "{r:?}");
    assert_eq!(openers(rt.path()).len(), 1);
}

/// H6: the wait for another process's login ends at the connect deadline,
/// with an error that says so.
#[test]
fn a_login_wait_ends_at_the_connect_deadline() {
    let rt = short_dir();
    let probe = ssh_with("ssh", rt.path(), &[]);
    let h = host();
    let fake = logging_fake(rt.path(), &[probe.control_path(&h).unwrap()]);
    let s = Ssh::new(
        &SshConfig {
            binary: fake.to_string_lossy().into_owned(),
            connect_timeout_ms: 400,
            ..SshConfig::default()
        },
        rt.path(),
    );
    ensure_private_dir(&s.socket_dir()).unwrap();
    let held = acquire_lock(
        &rt.path().join(LOGIN_LOCK),
        Instant::now() + Duration::from_secs(2),
    )
    .unwrap();
    let start = Instant::now();
    let r = retry_busy(|| s.connect(&h, false));
    let took = start.elapsed();
    drop(held);
    let e = r.unwrap_err();
    assert!(
        e.to_string()
            .contains("another agent-swarm is waiting for a login to finish"),
        "{e}"
    );
    assert!(
        took >= Duration::from_millis(400) && took < Duration::from_secs(3),
        "{took:?}"
    );
    assert!(openers(rt.path()).is_empty());
}

/// H6: the login lock is taken after the machine's own lock: a connect
/// that waits for its machine's lock (another connect of that machine)
/// does not hold up the login of another machine.
#[test]
fn a_connect_waiting_for_its_machine_does_not_block_other_machines() {
    let rt = short_dir();
    let probe = ssh_with("ssh", rt.path(), &[]);
    let a = host();
    let b = Remote {
        name: "other".into(),
        dest: "other".into(),
        bin: "agent-swarm".into(),
    };
    let fake = logging_fake(
        rt.path(),
        &[
            probe.control_path(&a).unwrap(),
            probe.control_path(&b).unwrap(),
        ],
    );
    let s = ssh_with(&fake.to_string_lossy(), rt.path(), &[]);
    ensure_private_dir(&s.socket_dir()).unwrap();
    let held = acquire_lock(
        &s.socket_dir().join("nugget.lock"),
        Instant::now() + Duration::from_secs(2),
    )
    .unwrap();
    let (s2, a2) = (s.clone(), a.clone());
    let t = std::thread::spawn(move || retry_busy(|| s2.connect(&a2, false)));
    std::thread::sleep(Duration::from_millis(200));
    let start = Instant::now();
    let r = retry_busy(|| s.connect(&b, false));
    assert!(matches!(r, Ok(Connected::Opened)), "{r:?}");
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "{:?}",
        start.elapsed()
    );
    drop(held);
    assert!(matches!(t.join().unwrap(), Ok(Connected::Opened)));
    assert_eq!(openers(rt.path()).len(), 2);
}

/// H6: connects of several machines at once never run two openers at the
/// same time (the login lock; each taker has its own descriptor, as
/// another process would).
#[test]
fn concurrent_connects_of_several_machines_open_one_at_a_time() {
    let rt = short_dir();
    let probe = ssh_with("ssh", rt.path(), &[]);
    let hosts: Vec<Remote> = (0..4)
        .map(|i| Remote {
            name: format!("m{i}"),
            dest: format!("m{i}"),
            bin: "agent-swarm".into(),
        })
        .collect();
    let cps: Vec<PathBuf> = hosts
        .iter()
        .map(|h| probe.control_path(h).unwrap())
        .collect();
    let fake = rt.path().join("fake-ssh");
    let mut cases = String::new();
    for cp in &cps {
        cases.push_str(&format!(
            "case \"$*\" in *'ControlPath={} '*) cp='{}' ;; esac\n",
            cp.display(),
            cp.display()
        ));
    }
    write_script(
        &fake,
        &format!(
            "#!/bin/sh\n{cases}case \"$*\" in\n\
             *'-O check'*) [ -f \"$cp\" ] && {{ echo 'Master running (pid=1)' >&2; exit 0; }}\n\
             echo \"Control socket connect($cp): No such file or directory\" >&2; exit 255 ;;\n\
             *ControlMaster=yes*) echo \"begin $cp\" >> '{log}'; sleep 0.2; echo \"end $cp\" >> '{log}'; \
             echo open > \"$cp\"; exit 0 ;;\nesac\nexit 1\n",
            log = rt.path().join("log").display()
        ),
    );
    let s = ssh_with(&fake.to_string_lossy(), rt.path(), &[]);
    ensure_private_dir(&s.socket_dir()).unwrap();
    let threads: Vec<_> = hosts
        .iter()
        .cloned()
        .map(|h| {
            let s = s.clone();
            std::thread::spawn(move || retry_busy(|| s.connect(&h, false)))
        })
        .collect();
    for t in threads {
        assert!(matches!(t.join().unwrap(), Ok(Connected::Opened)));
    }
    let log = std::fs::read_to_string(rt.path().join("log")).unwrap();
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(lines.len(), 8, "{log}");
    for pair in lines.chunks(2) {
        let cp = pair[0].strip_prefix("begin ").unwrap();
        assert_eq!(pair[1], format!("end {cp}"), "two at once: {log}");
    }
}

fn with_flag(s: Ssh) -> (Ssh, Arc<AtomicBool>) {
    let flag = Arc::new(AtomicBool::new(false));
    (s.with_cancel(Arc::clone(&flag)), flag)
}

/// Set `flag` after `after`.
fn cancel_after(flag: &Arc<AtomicBool>, after: Duration) -> std::thread::JoinHandle<()> {
    let flag = Arc::clone(flag);
    std::thread::spawn(move || {
        std::thread::sleep(after);
        flag.store(true, Ordering::SeqCst);
    })
}

/// The pids of the processes whose command line holds `marker`.
fn pids_with(marker: &str) -> Vec<i32> {
    let out = std::process::Command::new("pgrep")
        .args(["-f", "--", marker])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.trim().parse().ok())
        .collect()
}

/// Wait up to 2 s for nothing with `marker` to run; kill what is left (by
/// pid) and say whether anything was.
fn none_left(marker: &str) -> bool {
    let until = Instant::now() + Duration::from_secs(2);
    while !pids_with(marker).is_empty() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(20));
    }
    let left = pids_with(marker);
    for pid in &left {
        if let Some(p) = rustix::process::Pid::from_raw(*pid) {
            let _ = rustix::process::kill_process(p, rustix::process::Signal::KILL);
        }
    }
    left.is_empty()
}

/// Ends whatever runs with its marker when dropped, so that a test whose
/// assertion fails before its own `none_left` leaves no endless loop
/// behind.
struct Reap(String);

impl Drop for Reap {
    fn drop(&mut self) {
        none_left(&self.0);
    }
}

fn marker(what: &str) -> String {
    format!(
        "as-u-{what}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )
}

/// H3: a cancel ends the wait for the machine's connect lock and the wait
/// for another process's login.
#[test]
fn a_cancel_ends_the_waits_for_the_locks() {
    let rt = short_dir();
    let probe = ssh_with("ssh", rt.path(), &[]);
    let h = host();
    let fake = logging_fake(rt.path(), &[probe.control_path(&h).unwrap()]);
    for lock in ["ssh/nugget.lock", LOGIN_LOCK] {
        let (s, flag) = with_flag(ssh_with(&fake.to_string_lossy(), rt.path(), &[]));
        ensure_private_dir(&s.socket_dir()).unwrap();
        let held = acquire_lock(
            &rt.path().join(lock),
            Instant::now() + Duration::from_secs(2),
        )
        .unwrap();
        let canceller = cancel_after(&flag, Duration::from_millis(300));
        let start = Instant::now();
        let r = retry_busy(|| s.connect(&h, false));
        let took = start.elapsed();
        canceller.join().unwrap();
        drop(held);
        assert!(
            matches!(r, Err(SshError::Cancelled { .. })),
            "{lock}: {r:?}"
        );
        assert!(
            took >= Duration::from_millis(300) && took < Duration::from_secs(1),
            "{lock}: {took:?}"
        );
    }
    assert!(openers(rt.path()).is_empty());
    // a cancelled client starts nothing at all
    let (s, flag) = with_flag(ssh_with(&fake.to_string_lossy(), rt.path(), &[]));
    flag.store(true, Ordering::SeqCst);
    assert!(matches!(
        s.connect(&h, false),
        Err(SshError::Cancelled { .. })
    ));
    std::fs::write(s.control_path(&h).unwrap(), "").unwrap();
    assert!(matches!(s.check(&h), Err(SshError::Cancelled { .. })));
    assert!(matches!(
        s.run(&h, &[], None, None),
        Err(SshError::Cancelled { .. })
    ));
    assert!(!rt.path().join("calls").exists() || openers(rt.path()).is_empty());
    let calls = std::fs::read_to_string(rt.path().join("calls")).unwrap_or_default();
    assert_eq!(calls, "", "a call after the cancel");
}

/// H3, H4: a cancel ends the opener and a call in progress, with every
/// child of a wrapper script (its own process group).
#[test]
fn a_cancel_ends_the_opener_and_a_call_with_their_children() {
    let rt = short_dir();
    let m = marker("cancel");
    let _reap = Reap(m.clone());
    let fake = rt.path().join("fake-ssh");
    // every call (opener or not) runs a child that runs for ever
    write_script(
        &fake,
        &format!(
            "#!/bin/sh\ncase \"$*\" in *'-O check'*) echo 'Master running (pid=1)' >&2; exit 0 ;; esac\n\
             /bin/sh -c 'while :; do sleep 0.2; done' {m}\nexit 255\n"
        ),
    );
    let (s, flag) = with_flag(ssh_with(&fake.to_string_lossy(), rt.path(), &[]));
    let h = host();
    let canceller = cancel_after(&flag, Duration::from_millis(400));
    let start = Instant::now();
    let r = retry_busy(|| s.connect(&h, false));
    canceller.join().unwrap();
    assert!(matches!(r, Err(SshError::Cancelled { .. })), "{r:?}");
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "{:?}",
        start.elapsed()
    );
    assert!(none_left(&m), "the opener's child was left running");
    // a call
    flag.store(false, Ordering::SeqCst);
    std::fs::write(s.control_path(&h).unwrap(), "").unwrap();
    let canceller = cancel_after(&flag, Duration::from_millis(400));
    let start = Instant::now();
    let r = s.run(&h, &[], None, Some(Duration::from_secs(30)));
    canceller.join().unwrap();
    assert!(matches!(r, Err(SshError::Cancelled { .. })), "{r:?}");
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "{:?}",
        start.elapsed()
    );
    assert!(none_left(&m), "the call's child was left running");
}

/// H4: with a cancel flag a timeout ends the whole group too; one that
/// ignores SIGTERM is killed after the grace.
#[test]
fn with_a_cancel_flag_a_timeout_ends_the_wrappers_children() {
    let rt = short_dir();
    let m = marker("timeout");
    let _reap = Reap(m.clone());
    let fake = rt.path().join("fake-ssh");
    write_script(
        &fake,
        &format!(
            "#!/bin/sh\ntrap '' TERM\n\
             /bin/sh -c 'trap \"\" TERM; while :; do sleep 0.2; done' {m}\nexit 255\n"
        ),
    );
    let (s, flag) = with_flag(ssh_with(&fake.to_string_lossy(), rt.path(), &[]));
    let h = host();
    ensure_private_dir(&s.socket_dir()).unwrap();
    std::fs::write(s.control_path(&h).unwrap(), "").unwrap();
    let r = retry_busy(|| s.run(&h, &[], None, Some(Duration::from_millis(300))));
    assert!(
        matches!(r, Err(SshError::Timeout { op: "run", .. })),
        "{r:?}"
    );
    assert!(none_left(&m), "a timeout left the wrapper's child");
    // the same cancelled: SIGTERM is ignored, SIGKILL after the grace
    let canceller = cancel_after(&flag, Duration::from_millis(300));
    let start = Instant::now();
    let r = s.run(&h, &[], None, Some(Duration::from_secs(30)));
    canceller.join().unwrap();
    let took = start.elapsed();
    assert!(matches!(r, Err(SshError::Cancelled { .. })), "{r:?}");
    assert!(
        took >= Duration::from_millis(1_200) && took < Duration::from_secs(4),
        "{took:?}"
    );
    assert!(none_left(&m), "a cancel left the wrapper's child");
}

/// H4: only a client with a cancel flag starts its children in a group of
/// their own; without one (the command line) they stay in the caller's
/// group, so that a Ctrl-C at the terminal reaches them.
#[test]
fn only_a_client_with_a_cancel_flag_starts_its_children_in_their_own_group() {
    let rt = short_dir();
    let fake = rt.path().join("fake-ssh");
    // prints its pid and its process group
    write_script(
        &fake,
        "#!/bin/sh\ncase \"$*\" in *'-O check'*) echo 'Master running (pid=1)' >&2; exit 0 ;; esac\n\
         echo \"$$ $(cut -d' ' -f5 /proc/$$/stat)\"\n",
    );
    let h = host();
    let plain = ssh_with(&fake.to_string_lossy(), rt.path(), &[]);
    ensure_private_dir(&plain.socket_dir()).unwrap();
    std::fs::write(plain.control_path(&h).unwrap(), "").unwrap();
    let ours = rustix::process::getpgrp().as_raw_nonzero().get();
    let ids = |s: &Ssh| -> (i32, i32) {
        let out = retry_busy(|| s.run_line(&h, "x", None, None)).unwrap();
        let v: Vec<i32> = out
            .stdout
            .split_whitespace()
            .map(|w| w.parse().unwrap())
            .collect();
        (v[0], v[1])
    };
    let (_, group) = ids(&plain);
    assert_eq!(group, ours);
    let (with, _flag) = with_flag(plain.clone());
    let (pid, group) = ids(&with);
    assert_eq!(group, pid, "not a group of its own");
    assert_ne!(group, ours);
}

/// H11: a stale socket file is removed without waiting, only under the
/// machine's lock and only while it is still stale.
#[test]
fn remove_stale_removes_only_a_still_stale_socket_under_the_lock() {
    let rt = short_dir();
    let fake = rt.path().join("fake-ssh");
    // the check: open when the file says so, else nothing listens on it
    write_script(
        &fake,
        &format!(
            "#!/bin/sh\necho x >> '{calls}'\ncp=$(for a; do case \"$a\" in ControlPath=*) echo \"${{a#ControlPath=}}\";; esac; done)\n\
             if [ \"$(cat \"$cp\")\" = open ]; then echo 'Master running (pid=1)' >&2; exit 0; fi\n\
             echo 'Control socket connect(x): Connection refused' >&2; exit 255\n",
            calls = rt.path().join("calls").display()
        ),
    );
    let s = ssh_with(&fake.to_string_lossy(), rt.path(), &[]);
    let h = host();
    ensure_private_dir(&s.socket_dir()).unwrap();
    let cp = s.control_path(&h).unwrap();
    // no file: nothing to do
    assert_eq!(retry_busy(|| s.remove_stale(&h)).unwrap(), Check::Closed);
    // a connect holds the lock: left to it, at once
    std::fs::write(&cp, "stale").unwrap();
    let held = acquire_lock(
        &s.socket_dir().join("nugget.lock"),
        Instant::now() + Duration::from_secs(2),
    )
    .unwrap();
    let start = Instant::now();
    assert_eq!(retry_busy(|| s.remove_stale(&h)).unwrap(), Check::Stale);
    assert!(start.elapsed() < Duration::from_millis(500));
    assert!(cp.exists());
    drop(held);
    // (taken without waiting: another test thread's child can hold a copy
    // of the lock's descriptor between its fork and its exec, so a "busy"
    // right after the drop is tried again for a moment)
    let free = || {
        let until = Instant::now() + Duration::from_secs(2);
        loop {
            let r = retry_busy(|| s.remove_stale(&h)).unwrap();
            if r != Check::Stale || Instant::now() >= until {
                return r;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    // open again by now: kept
    std::fs::write(&cp, "open").unwrap();
    assert_eq!(free(), Check::Open);
    assert!(cp.exists());
    // still stale: removed
    std::fs::write(&cp, "stale").unwrap();
    assert_eq!(free(), Check::Closed);
    assert!(!cp.exists());
    // no socket directory at all: nothing to do, no error
    let other = ssh_with(&fake.to_string_lossy(), &rt.path().join("none"), &[]);
    assert_eq!(other.remove_stale(&h).unwrap(), Check::Closed);
}

/// A fake ssh for the login lock tests: `-O check` says open while the
/// control path holds `open`; on `stale` it waits `check_s` seconds, then
/// says nothing listens. The opener waits `open_s` seconds, then makes the
/// control path (`open`). Every call is logged to `<dir>/calls`.
fn timed_fake(dir: &Path, cp: &Path, check_s: &str, open_s: &str) -> PathBuf {
    let fake = dir.join("fake-ssh");
    write_script(
        &fake,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{calls}'\ncp='{cp}'\n\
             case \"$*\" in\n\
             *'-O check'*) if [ \"$(cat \"$cp\" 2>/dev/null)\" = open ]; then echo 'Master running (pid=1)' >&2; exit 0; fi\n\
             if [ -e \"$cp\" ]; then sleep {check_s}; echo \"Control socket connect($cp): Connection refused\" >&2; exit 255; fi\n\
             echo \"Control socket connect($cp): No such file or directory\" >&2; exit 255 ;;\n\
             *ControlMaster=yes*) sleep {open_s}; echo open > \"$cp\"; exit 0 ;;\n\
             esac\nexit 1\n",
            calls = dir.join("calls").display(),
            cp = cp.display()
        ),
    );
    fake
}

/// S2: a connect that waited most of its time limit for another process's
/// login still gets the whole time limit for its own opener.
#[test]
fn the_opener_gets_its_own_time_limit_after_a_long_wait_for_another_login() {
    let rt = short_dir();
    let probe = ssh_with("ssh", rt.path(), &[]);
    let h = host();
    let fake = timed_fake(rt.path(), &probe.control_path(&h).unwrap(), "0", "0.3");
    let s = Ssh::new(
        &SshConfig {
            binary: fake.to_string_lossy().into_owned(),
            connect_timeout_ms: 1_000,
            ..SshConfig::default()
        },
        rt.path(),
    );
    ensure_private_dir(&s.socket_dir()).unwrap();
    let held = acquire_lock(
        &rt.path().join(LOGIN_LOCK),
        Instant::now() + Duration::from_secs(2),
    )
    .unwrap();
    let (s2, h2) = (s.clone(), h.clone());
    let t = std::thread::spawn(move || retry_busy(|| s2.connect(&h2, false)));
    std::thread::sleep(Duration::from_millis(900));
    drop(held);
    let r = t.join().unwrap();
    assert!(matches!(r, Ok(Connected::Opened)), "{r:?}");
    assert_eq!(openers(rt.path()).len(), 1);
}

/// S2: when the login lock is only taken after the connect's deadline (the
/// checks before it took the time), no opener is started at all.
#[test]
fn no_opener_starts_once_the_deadline_has_passed() {
    let rt = short_dir();
    let probe = ssh_with("ssh", rt.path(), &[]);
    let h = host();
    let cp = probe.control_path(&h).unwrap();
    // two checks of a stale socket, 0.2 s each, against a 300 ms limit
    let fake = timed_fake(rt.path(), &cp, "0.2", "0");
    let s = Ssh::new(
        &SshConfig {
            binary: fake.to_string_lossy().into_owned(),
            connect_timeout_ms: 300,
            ..SshConfig::default()
        },
        rt.path(),
    );
    ensure_private_dir(&s.socket_dir()).unwrap();
    std::fs::write(&cp, "stale").unwrap();
    let r = retry_busy(|| s.connect(&h, false));
    assert!(matches!(r, Err(SshError::OtherLogin { .. })), "{r:?}");
    assert!(
        openers(rt.path()).is_empty(),
        "an opener after the deadline: {:?}",
        openers(rt.path())
    );
}

/// S3: the login lock is given back as soon as the opener has ended, not
/// after the checks that follow it (they cannot start a login).
#[test]
fn the_login_lock_is_free_once_the_opener_has_ended() {
    let rt = short_dir();
    let probe = ssh_with("ssh", rt.path(), &[]);
    let h = host();
    let cp = probe.control_path(&h).unwrap();
    let ended = rt.path().join("opener-ended");
    let fake = rt.path().join("fake-ssh");
    // the opener succeeds at once; the check after it hangs 2 s and fails
    write_script(
        &fake,
        &format!(
            "#!/bin/sh\ncp='{cp}'\n\
             case \"$*\" in\n\
             *'-O check'*) [ -e \"$cp\" ] || {{ echo \"Control socket connect($cp): No such file or directory\" >&2; exit 255; }}\n\
             sleep 2; echo 'mux_client: read from master failed' >&2; exit 255 ;;\n\
             *'-O exit'*) exit 0 ;;\n\
             *ControlMaster=yes*) echo open > \"$cp\"; : > '{ended}'; exit 0 ;;\n\
             esac\nexit 1\n",
            cp = cp.display(),
            ended = ended.display()
        ),
    );
    let s = ssh_with(&fake.to_string_lossy(), rt.path(), &[]);
    ensure_private_dir(&s.socket_dir()).unwrap();
    let (s2, h2) = (s.clone(), h.clone());
    let t = std::thread::spawn(move || retry_busy(|| s2.connect(&h2, false)));
    let until = Instant::now() + Duration::from_secs(5);
    while !ended.exists() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(ended.exists(), "the opener never ran");
    // (a moment for the opener's exit to be seen; far less than the 2 s
    // check)
    let r = acquire_lock(
        &rt.path().join(LOGIN_LOCK),
        Instant::now() + Duration::from_millis(800),
    );
    let finished_before = t.is_finished();
    assert!(r.is_ok(), "the login lock was still held: {r:?}");
    assert!(!finished_before, "the connect had already returned");
    drop(r);
    let r = t.join().unwrap();
    assert!(r.is_err(), "{r:?}");
}

/// Y1: `Spawn` means that no client was started. A client that ran and
/// cannot be waited for (here another thread collected it first) is
/// another error.
#[test]
fn a_client_that_cannot_be_waited_for_is_not_a_spawn_error() {
    use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};
    let rt = short_dir();
    let fake = rt.path().join("fake-ssh");
    let pid_file = rt.path().join("pid");
    // tells its pid, keeps its pipes open after it has exited (a child
    // holds them), and exits a moment later
    write_script(
        &fake,
        &format!(
            "#!/bin/sh\necho $$ > '{p}.tmp'; mv '{p}.tmp' '{p}'\n\
             sleep 0.6 &\nsleep 0.2\nexit 0\n",
            p = pid_file.display()
        ),
    );
    let s = ssh_with(&fake.to_string_lossy(), rt.path(), &[]);
    let h = host();
    ensure_private_dir(&s.socket_dir()).unwrap();
    std::fs::write(s.control_path(&h).unwrap(), "").unwrap();
    // The collecting thread usually wins against the call's polling; tried
    // a few times so that one lost race does not decide the test.
    let mut seen = Vec::new();
    for _ in 0..10 {
        let _ = std::fs::remove_file(&pid_file);
        let pf = pid_file.clone();
        let reaper = std::thread::spawn(move || {
            let until = Instant::now() + Duration::from_secs(5);
            while !pf.exists() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(2));
            }
            let pid: i32 = std::fs::read_to_string(&pf)
                .unwrap()
                .trim()
                .parse()
                .unwrap();
            let pid = Pid::from_raw(pid).unwrap();
            let _ = waitid(WaitId::Pid(pid), WaitIdOptions::EXITED);
        });
        let r = retry_busy(|| s.run_line(&h, "x", None, None));
        reaper.join().unwrap();
        // let the background sleep end before the next round
        std::thread::sleep(Duration::from_millis(500));
        match r {
            Ok(_) => continue,
            Err(e) => {
                seen.push(format!("{e:?}"));
                assert!(
                    matches!(e, SshError::Failed { .. }),
                    "not a Failed error: {e:?}"
                );
                assert!(e.to_string().contains("waiting for"), "{e}");
                return;
            }
        }
    }
    panic!("the call was never collected by the other thread: {seen:?}");
}

/// Calls of the wait note of `the_wait_note_is_called_once_and_only_for_a_wait`.
static NOTES: AtomicUsize = AtomicUsize::new(0);

fn count_note(h: &Remote) {
    assert_eq!(h.name, "nugget");
    NOTES.fetch_add(1, Ordering::SeqCst);
}

/// S1: the wait note is called once per connect that waits for another
/// login (the login lock, or the machine's lock held for longer than a
/// moment), and not when nothing or only a short check holds them.
#[test]
fn the_wait_note_is_called_once_and_only_for_a_wait() {
    let rt = short_dir();
    let probe = ssh_with("ssh", rt.path(), &[]);
    let h = host();
    let cp = probe.control_path(&h).unwrap();
    let fake = logging_fake(rt.path(), std::slice::from_ref(&cp));
    let s = ssh_with(&fake.to_string_lossy(), rt.path(), &[]).with_wait_note(count_note);
    ensure_private_dir(&s.socket_dir()).unwrap();
    let hold = |path: PathBuf, for_ms: u64| {
        let l = acquire_lock(&path, Instant::now() + Duration::from_secs(2)).unwrap();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(for_ms));
            drop(l);
        })
    };
    // nothing held
    assert!(matches!(
        retry_busy(|| s.connect(&h, false)),
        Ok(Connected::Opened)
    ));
    assert_eq!(NOTES.load(Ordering::SeqCst), 0);
    // the machine's lock held only for a moment (a check of another process)
    std::fs::remove_file(&cp).unwrap();
    let t = hold(s.socket_dir().join("nugget.lock"), 50);
    assert!(retry_busy(|| s.connect(&h, false)).is_ok());
    t.join().unwrap();
    assert_eq!(NOTES.load(Ordering::SeqCst), 0);
    // another login running: said once
    std::fs::remove_file(&cp).unwrap();
    let t = hold(rt.path().join(LOGIN_LOCK), 500);
    assert!(retry_busy(|| s.connect(&h, false)).is_ok());
    t.join().unwrap();
    assert_eq!(NOTES.load(Ordering::SeqCst), 1);
    // another connect of this machine (its login): said once, also when
    // the login lock is then busy too
    std::fs::remove_file(&cp).unwrap();
    let t1 = hold(s.socket_dir().join("nugget.lock"), 600);
    let t2 = hold(rt.path().join(LOGIN_LOCK), 900);
    assert!(retry_busy(|| s.connect(&h, false)).is_ok());
    t1.join().unwrap();
    t2.join().unwrap();
    assert_eq!(NOTES.load(Ordering::SeqCst), 2);
}

// ----- the runtime directory before every use ----------------------------------

/// A fake ssh that leaves `ran` behind and answers every call as an open
/// connection would: anything that reaches it has used the socket dir.
fn answering_fake(dir: &Path) -> (PathBuf, PathBuf) {
    let fake = dir.join("fake-ssh");
    let ran = dir.join("ran");
    write_script(
        &fake,
        &format!(
            "#!/bin/sh\necho \"$*\" >> '{}'\n\
             case \"$*\" in *'-O check'*) echo 'Master running (pid=1)' >&2; exit 0 ;; esac\n\
             case \"$*\" in *'-O exit'*) echo 'Exit request sent.' >&2; exit 0 ;; esac\n\
             echo hello\n",
            ran.display()
        ),
    );
    (fake, ran)
}

/// A socket dir that others can enter (made by someone else in a shared
/// `/tmp`, say) is refused by every use, not only by `connect`: a program
/// of theirs behind the socket would otherwise be taken for the shared
/// connection. No ssh runs, no lock file is made, and the error names the
/// directory and its mode. (Another owner cannot be set up without root;
/// it is the same branch as the mode.)
#[test]
fn a_socket_dir_open_to_others_is_refused_before_any_use() {
    use std::os::unix::fs::PermissionsExt;
    let rt = short_dir();
    let (fake, ran) = answering_fake(rt.path());
    let s = ssh_with(&fake.to_string_lossy(), rt.path(), &[]);
    let h = host();
    let sd = s.socket_dir();
    std::fs::create_dir(&sd).unwrap();
    std::fs::set_permissions(&sd, std::fs::Permissions::from_mode(0o755)).unwrap();
    let cp = s.control_path(&h).unwrap();
    std::fs::write(&cp, "").unwrap();
    let named = |e: &SshError| {
        let t = e.to_string();
        assert!(matches!(e, SshError::Runtime(_)), "{e:?}");
        assert!(t.contains(&sd.display().to_string()), "{t}");
        assert!(t.contains("mode 755") && t.contains("0700"), "{t}");
    };
    named(&s.check(&h).unwrap_err());
    assert!(!s.connected(&h));
    assert_eq!(s.master_pid(&h), None);
    let e = s.try_run(&h, &["list".into()], None, None).unwrap_err();
    assert!(!e.started, "{e:?}");
    named(&e.error);
    named(&s.run_line(&h, "true", None, None).unwrap_err());
    // also at a terminal: no quiet fallback to a direct login
    named(&s.foreground_command(&h, "true", false).unwrap_err());
    named(&s.run_foreground(&h, &[], false).unwrap_err());
    named(&s.remove_stale(&h).unwrap_err());
    named(&s.disconnect(&h).unwrap_err());
    named(&s.connect(&h, false).unwrap_err());
    assert!(!sd.join("nugget.lock").exists(), "no lock file was made");
    assert!(!rt.path().join(LOGIN_LOCK).exists());
    assert!(
        !ran.exists(),
        "ssh ran: {:?}",
        std::fs::read_to_string(&ran)
    );
    // left as it was
    assert_eq!(
        std::fs::metadata(&sd).unwrap().permissions().mode() & 0o777,
        0o755
    );
    assert!(cp.exists());

    // a runtime dir open to others is refused the same way (its `ssh` dir
    // is private)
    std::fs::set_permissions(&sd, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::set_permissions(rt.path(), std::fs::Permissions::from_mode(0o711)).unwrap();
    let e = s.check(&h).unwrap_err().to_string();
    assert!(
        e.contains(&rt.path().display().to_string()) && e.contains("mode 711"),
        "{e}"
    );
    assert!(!s.try_run(&h, &[], None, None).unwrap_err().started);
    std::fs::set_permissions(rt.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(!ran.exists());
    // once private it is used
    assert_eq!(retry_busy(|| s.check(&h)).unwrap(), Check::Open);
    assert!(ran.exists());
}

/// A runtime dir or socket dir that does not exist means "no connection":
/// nothing is created by any call but `connect`, and no ssh runs.
#[test]
fn a_missing_socket_dir_is_not_connected_and_nothing_is_created() {
    let root = short_dir();
    let (fake, ran) = answering_fake(root.path());
    let h = host();
    for rt in [root.path().join("gone"), root.path().to_path_buf()] {
        let s = ssh_with(&fake.to_string_lossy(), &rt, &[]);
        assert_eq!(s.check(&h).unwrap(), Check::Closed);
        assert!(!s.connected(&h));
        assert_eq!(s.master_pid(&h), None);
        let e = s.try_run(&h, &["list".into()], None, None).unwrap_err();
        assert!(!e.started);
        assert!(matches!(e.error, SshError::NotConnected(_)), "{e:?}");
        assert_eq!(s.remove_stale(&h).unwrap(), Check::Closed);
        assert!(!s.disconnect(&h).unwrap());
        assert!(!s.socket_dir().exists(), "{}", rt.display());
        assert!(!ran.exists());
    }
    assert!(!root.path().join("gone").exists());
    assert!(!root.path().join(LOGIN_LOCK).exists());
}

/// A lock file whose name is a symbolic link is not followed: the link's
/// target is never created (the machine's lock and the login lock).
#[test]
fn a_lock_file_that_is_a_symbolic_link_is_not_followed() {
    let rt = short_dir();
    let fake = rt.path().join("fake-ssh");
    // every check: a stale socket (nothing listens on it)
    write_script(
        &fake,
        "#!/bin/sh\necho 'Control socket connect(x): Connection refused' >&2\nexit 255\n",
    );
    let s = ssh_with(&fake.to_string_lossy(), rt.path(), &[]);
    let h = host();
    ensure_private_dir(&s.socket_dir()).unwrap();
    let cp = s.control_path(&h).unwrap();
    std::fs::write(&cp, "").unwrap();
    let target = rt.path().join("target");
    std::os::unix::fs::symlink(&target, s.socket_dir().join("nugget.lock")).unwrap();
    let e = retry_busy(|| s.remove_stale(&h)).unwrap_err().to_string();
    assert!(
        e.contains("nugget.lock") && e.contains("symbolic link"),
        "{e}"
    );
    let e = retry_busy(|| s.connect(&h, false)).unwrap_err().to_string();
    assert!(
        e.contains("nugget.lock") && e.contains("symbolic link"),
        "{e}"
    );
    assert!(!target.exists(), "the link was followed");
    assert!(cp.exists(), "nothing was removed without the lock");

    // the login lock
    std::fs::remove_file(s.socket_dir().join("nugget.lock")).unwrap();
    std::os::unix::fs::symlink(&target, rt.path().join(LOGIN_LOCK)).unwrap();
    let e = retry_busy(|| s.connect(&h, false)).unwrap_err().to_string();
    assert!(e.contains(LOGIN_LOCK) && e.contains("symbolic link"), "{e}");
    assert!(!target.exists(), "the link was followed");
}

/// A socket dir that is a symbolic link of this user's is followed, and
/// what it points to is checked like the dir itself: a link to a dir open
/// to others is refused by every use, a link to a private one is used.
#[test]
fn a_socket_dir_that_is_a_symbolic_link_is_checked_where_it_points() {
    use std::os::unix::fs::PermissionsExt;
    let rt = short_dir();
    let (fake, ran) = answering_fake(rt.path());
    let s = ssh_with(&fake.to_string_lossy(), rt.path(), &[]);
    let h = host();
    let open = rt.path().join("open");
    std::fs::create_dir(&open).unwrap();
    std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).unwrap();
    std::fs::write(open.join("nugget.sock"), "").unwrap();
    std::os::unix::fs::symlink(&open, s.socket_dir()).unwrap();
    let e = s.check(&h).unwrap_err().to_string();
    assert!(e.contains("mode 777"), "{e}");
    assert!(!s.try_run(&h, &[], None, None).unwrap_err().started);
    assert!(s.remove_stale(&h).is_err());
    assert!(!open.join("nugget.lock").exists());
    assert!(!ran.exists());
    // a link that leads nowhere: nothing there
    std::fs::remove_file(s.socket_dir()).unwrap();
    std::os::unix::fs::symlink(rt.path().join("nowhere"), s.socket_dir()).unwrap();
    assert_eq!(s.check(&h).unwrap(), Check::Closed);
    assert!(!rt.path().join("nowhere").exists());
    // a link to a private dir of this user's: used as before
    std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::remove_file(s.socket_dir()).unwrap();
    std::os::unix::fs::symlink(&open, s.socket_dir()).unwrap();
    assert_eq!(retry_busy(|| s.check(&h)).unwrap(), Check::Open);
}

// ----- the foreground, the opener's and disconnect's failures ------------------

/// A fake that logs its arguments to `calls`, answers `-O check` as an open
/// connection while `<dir>/open` exists, and ends every other call with
/// exit 7 (or with what `<dir>/mode` says, for an opener).
fn mode_fake(dir: &Path) -> PathBuf {
    let fake = dir.join("fake-ssh");
    write_script(
        &fake,
        &format!(
            "#!/bin/sh\nd='{d}'\nprintf '%s\\n' \"$*\" >> \"$d/calls\"\n\
             case \"$*\" in *'-O check'*)\n\
               if [ -e \"$d/open\" ]; then echo 'Master running (pid=1)' >&2; exit 0; fi\n\
               echo 'Control socket connect(x): No such file or directory' >&2; exit 255 ;;\n\
             esac\n\
             case \"$*\" in *ControlMaster=yes*)\n\
               case $(cat \"$d/mode\" 2>/dev/null) in\n\
                 odd) echo 'something odd happened' >&2; exit 3 ;;\n\
                 guard) echo 'Connection closed by UNKNOWN port 65535' >&2; exit 255 ;;\n\
                 silent) exit 0 ;;\n\
                 warning) echo 'Warning: nothing was shared' >&2; exit 0 ;;\n\
               esac ;;\n\
             esac\nexit 7\n",
            d = dir.display()
        ),
    );
    fake
}

fn calls_in(dir: &Path) -> Vec<String> {
    std::fs::read_to_string(dir.join("calls"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

/// `run_foreground` runs the guarded command over the open connection with
/// the person's own log level and returns its exit status as it is;
/// without a connection (and no terminal) it runs nothing.
#[test]
fn run_foreground_runs_the_guarded_command_and_returns_its_status() {
    use std::io::IsTerminal;
    let rt = short_dir();
    let fake = mode_fake(rt.path());
    let s = ssh_with(&fake.to_string_lossy(), rt.path(), &["-F", "/x/cfg"]);
    let h = host();
    ensure_private_dir(&s.socket_dir()).unwrap();
    std::fs::write(s.control_path(&h).unwrap(), "").unwrap();
    std::fs::write(rt.path().join("open"), "").unwrap();
    let st = retry_busy(|| s.run_foreground(&h, &["list".into(), "it's".into()], false)).unwrap();
    assert_eq!(st.code(), Some(7));
    let calls = calls_in(rt.path());
    let run = calls.last().unwrap();
    assert!(
        run.contains("-o ControlMaster=no -o ProxyCommand=false -o BatchMode=yes -F /x/cfg -T -- "),
        "{run}"
    );
    assert!(
        run.ends_with(r"-- me@nugget.lan agent-swarm list 'it'\''s'"),
        "{run}"
    );
    assert!(!run.contains("LogLevel"), "the person's own level: {run}");
    let st = s.run_foreground(&h, &[], true).unwrap();
    assert_eq!(st.code(), Some(7));
    let calls = calls_in(rt.path());
    let run = calls.last().unwrap();
    assert!(
        run.contains("-o EscapeChar=none") && run.contains(" -tt -- "),
        "{run}"
    );

    // no connection, no terminal: nothing runs past the check
    if !(std::io::stdin().is_terminal() && std::io::stderr().is_terminal()) {
        std::fs::remove_file(rt.path().join("open")).unwrap();
        let before = calls_in(rt.path()).len();
        assert!(matches!(
            s.run_foreground(&h, &[], false),
            Err(SshError::NotConnected(n)) if n == "nugget"
        ));
        let calls = calls_in(rt.path());
        assert_eq!(calls.len(), before + 1, "{calls:?}");
        assert!(calls.last().unwrap().contains("-O check"));
    }
    // the ssh program is missing
    let s = ssh_with("/nonexistent/ssh", rt.path(), &[]);
    assert!(matches!(
        s.run_foreground(&h, &[], false),
        Err(SshError::NotFound(_))
    ));
}

/// `attach_command` (the TUI's attach there) checks the directories like
/// every other use of the socket, without running anything: a runtime or
/// `ssh` directory open to others is the directory's error, a missing
/// `ssh` directory is "not connected", and a private one gives the guarded
/// client with a terminal asked for and ssh's log level (its stderr is
/// read). (A directory of another owner cannot be made without root; it
/// is the same branch of [`check_private_dir`] as the mode.)
#[test]
fn the_attach_command_needs_private_directories_and_is_the_guarded_client() {
    use std::os::unix::fs::PermissionsExt;
    let rt = short_dir();
    let (fake, ran) = answering_fake(rt.path());
    let s = ssh_with(&fake.to_string_lossy(), rt.path(), &["-F", "/x/cfg"]);
    let h = host();
    // no `ssh` directory: nothing can be connected, nothing is created
    assert!(matches!(
        s.attach_command(&h, "attach it"),
        Err(SshError::NotConnected(n)) if n == "nugget"
    ));
    assert!(!s.socket_dir().exists());
    // the `ssh` directory open to others
    let sd = s.socket_dir();
    std::fs::create_dir(&sd).unwrap();
    std::fs::set_permissions(&sd, std::fs::Permissions::from_mode(0o755)).unwrap();
    let e = s.attach_command(&h, "attach it").unwrap_err();
    assert!(matches!(e, SshError::Runtime(_)), "{e:?}");
    let t = e.to_string();
    assert!(
        t.contains(&sd.display().to_string()) && t.contains("mode 755"),
        "{t}"
    );
    // the runtime directory open to others, its `ssh` directory private
    std::fs::set_permissions(&sd, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::set_permissions(rt.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let t = s.attach_command(&h, "attach it").unwrap_err().to_string();
    assert!(
        t.contains(&rt.path().display().to_string()) && t.contains("mode 755"),
        "{t}"
    );
    std::fs::set_permissions(rt.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    // private: the guarded client, no socket needed yet (the guard ends
    // it at once without a connection)
    let cmd = s.attach_command(&h, "attach it").unwrap();
    assert_eq!(cmd.get_program(), fake.as_os_str());
    let args: Vec<String> = cmd
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let cp = s.control_path(&h).unwrap();
    assert_eq!(args, s.guarded_args(&h, &cp, "attach it", true));
    let joined = args.join(" ");
    assert!(joined.contains("-o LogLevel=INFO"), "{joined}");
    assert!(joined.contains("-o EscapeChar=none"), "{joined}");
    assert!(
        joined.ends_with("-F /x/cfg -tt -- me@nugget.lan attach it"),
        "{joined}"
    );
    assert!(!ran.exists(), "nothing ran");
}

/// An opener that fails, or that ends without leaving a connection, is a
/// plain failure with ssh's text (never "not connected": the opener has no
/// guard), and its error file is gone afterwards.
#[test]
fn an_opener_that_fails_or_leaves_no_connection_is_an_error() {
    let rt = short_dir();
    let fake = mode_fake(rt.path());
    let s = ssh_with(&fake.to_string_lossy(), rt.path(), &[]);
    let h = host();
    type Want = fn(&SshError) -> bool;
    let cases: [(&str, Want); 4] = [
        ("odd", |e| {
            matches!(e, SshError::Failed { code: Some(3), stderr, .. }
                if stderr == "something odd happened")
        }),
        ("guard", |e| {
            matches!(e, SshError::Failed { code: Some(255), stderr, .. }
                if stderr.contains("UNKNOWN port 65535"))
        }),
        ("silent", |e| {
            matches!(e, SshError::Failed { code: Some(0), stderr, .. }
                if stderr == "ssh exited without leaving a shared connection")
        }),
        ("warning", |e| {
            matches!(e, SshError::Failed { code: Some(0), stderr, .. }
                if stderr == "Warning: nothing was shared")
        }),
    ];
    for (mode, want) in cases {
        std::fs::write(rt.path().join("mode"), mode).unwrap();
        let e = retry_busy(|| s.connect(&h, false)).unwrap_err();
        assert!(want(&e), "{mode}: {e:?}");
        let mut left: Vec<String> = std::fs::read_dir(s.socket_dir())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, ["nugget.lock"], "{mode}");
    }
}

/// A non-interactive opener that is still running at its time limit is
/// killed (with a cancel flag: its whole process group, a wrapper's child
/// too) and the connect is a timeout.
#[test]
fn a_non_interactive_opener_past_its_time_limit_is_killed() {
    for flag in [false, true] {
        let rt = short_dir();
        let m = marker("opener-limit");
        let _reap = Reap(m.clone());
        let fake = rt.path().join("fake-ssh");
        write_script(
            &fake,
            &format!(
                "#!/bin/sh\ncase \"$*\" in *'-O check'*) \
                 echo 'Control socket connect(x): No such file or directory' >&2; exit 255 ;; esac\n\
                 /bin/sh -c 'while :; do sleep 0.1; done' {m} &\nwait\n"
            ),
        );
        let s = Ssh::new(
            &SshConfig {
                binary: fake.to_string_lossy().into_owned(),
                connect_timeout_ms: 300,
                ..SshConfig::default()
            },
            rt.path(),
        );
        let s = if flag { with_flag(s).0 } else { s };
        let h = host();
        let start = Instant::now();
        let r = retry_busy(|| s.connect(&h, false));
        assert!(
            matches!(
                r,
                Err(SshError::Timeout {
                    op: "connect",
                    ms: 300,
                    ..
                })
            ),
            "{flag}: {r:?}"
        );
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "{:?}",
            start.elapsed()
        );
        assert!(!s.socket_dir().join("nugget.err").exists());
        if flag {
            assert!(none_left(&m), "the opener's child was left running");
        }
    }
}

/// An interactive opener (it has the terminal, perhaps at a prompt) that a
/// cancel ends is asked to end first (SIGTERM), like one at its time limit.
#[test]
fn a_cancelled_interactive_opener_is_asked_to_end_first() {
    let rt = short_dir();
    let fake = rt.path().join("fake-ssh");
    write_script(
        &fake,
        &format!(
            "#!/bin/sh\nd={d}\n\
             case \"$*\" in *'-O check'*) exit 255 ;; esac\n\
             echo started > \"$d/started\"\n\
             trap 'echo term > \"$d/sig\"; kill $! 2>/dev/null; exit 1' TERM\n\
             sleep 30 &\nwait\n",
            d = rt.path().display()
        ),
    );
    let (s, flag) = with_flag(ssh_with(&fake.to_string_lossy(), rt.path(), &[]));
    let h = host();
    let started = rt.path().join("started");
    let setter = {
        let flag = Arc::clone(&flag);
        let started = started.clone();
        std::thread::spawn(move || {
            let until = Instant::now() + Duration::from_secs(20);
            while !started.exists() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(10));
            }
            flag.store(true, Ordering::SeqCst);
        })
    };
    let r = retry_busy(|| s.connect(&h, true));
    setter.join().unwrap();
    assert!(matches!(r, Err(SshError::Cancelled { .. })), "{r:?}");
    assert!(started.exists());
    assert!(
        rt.path().join("sig").exists(),
        "the opener was killed without SIGTERM"
    );
}

/// `disconnect`: an `-O exit` that hangs is a timeout; one that is answered
/// while the connection stays open is an error after the wait; a stale
/// socket whose lock another connect holds is left to that connect.
#[test]
fn disconnect_reports_an_exit_that_hangs_or_leaves_the_connection_open() {
    let rt = short_dir();
    let fake = rt.path().join("fake-ssh");
    write_script(
        &fake,
        &format!(
            "#!/bin/sh\nd={d}\n\
             case \"$*\" in\n\
             *'-O check'*) [ -e \"$d/stale\" ] && \
             {{ echo 'Control socket connect(x): Connection refused' >&2; exit 255; }}\n\
               echo 'Master running (pid=1)' >&2; exit 0 ;;\n\
             *'-O exit'*) [ -e \"$d/hang\" ] && {{ while :; do sleep 0.1; done; }}\n\
               echo 'Exit request sent.' >&2; exit 0 ;;\n\
             esac\nexit 1\n",
            d = rt.path().display()
        ),
    );
    let s = Ssh::new(
        &SshConfig {
            binary: fake.to_string_lossy().into_owned(),
            command_timeout_ms: 400,
            ..SshConfig::default()
        },
        rt.path(),
    );
    let h = host();
    ensure_private_dir(&s.socket_dir()).unwrap();
    let cp = s.control_path(&h).unwrap();
    std::fs::write(&cp, "").unwrap();
    std::fs::write(rt.path().join("hang"), "").unwrap();
    let r = retry_busy(|| s.disconnect(&h));
    assert!(
        matches!(
            r,
            Err(SshError::Timeout {
                op: "exit",
                ms: 400,
                ..
            })
        ),
        "{r:?}"
    );
    assert!(cp.exists());
    std::fs::remove_file(rt.path().join("hang")).unwrap();
    // answered, and still open after the wait
    let start = Instant::now();
    let e = s.disconnect(&h).unwrap_err();
    assert!(
        matches!(&e, SshError::Failed { stderr, .. } if stderr.contains("still open 2 s after")),
        "{e:?}"
    );
    assert!(start.elapsed() >= DISCONNECT_WAIT, "{:?}", start.elapsed());
    assert!(cp.exists());
    // stale, and another connect holds the lock: left to it
    std::fs::write(rt.path().join("stale"), "").unwrap();
    let held = acquire_lock(&s.socket_dir().join("nugget.lock"), Instant::now()).unwrap();
    assert!(!s.disconnect(&h).unwrap());
    assert!(cp.exists(), "removed under another one's lock");
    drop(held);
    assert!(!s.disconnect(&h).unwrap());
    assert!(!cp.exists(), "a stale socket with a free lock is removed");
}

/// The socket file that `disconnect` waits for is the one it holds: the
/// same file however it is written to or has its mode changed; never a
/// file made at the path after it was removed (held, its inode cannot be
/// given out again); a link is looked at itself; nothing there is none.
#[test]
fn a_held_file_is_the_same_file_until_it_is_replaced() {
    use std::os::unix::fs::PermissionsExt;
    let dir = short_dir();
    let p = dir.path().join("s.sock");
    assert!(HeldFile::open(&p).unwrap().is_none(), "nothing there");

    std::fs::write(&p, "open\n").unwrap();
    let held = HeldFile::open(&p).unwrap().unwrap();
    assert!(held.is_at(&p));
    std::fs::write(&p, "stale\n").unwrap();
    assert!(held.is_at(&p), "rewritten in place");
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert!(held.is_at(&p), "its mode changed");
    std::fs::remove_file(&p).unwrap();
    assert!(!held.is_at(&p), "gone");
    assert!(!held.is_at(&dir.path().join("other")));

    // removed and made again while the old one is held: never the same,
    // also where a freed inode number is given out again at once
    for i in 0..300 {
        std::fs::write(&p, "open\n").unwrap();
        let held = HeldFile::open(&p).unwrap().unwrap();
        std::fs::remove_file(&p).unwrap();
        std::fs::write(&p, "reopened\n").unwrap();
        assert!(
            !held.is_at(&p),
            "round {i}: a new file taken for the held one"
        );
        std::fs::remove_file(&p).unwrap();
    }

    // a link is looked at itself, not followed, also when it dangles
    let target = dir.path().join("t");
    let link = dir.path().join("l.sock");
    std::fs::write(&target, "open\n").unwrap();
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let held_link = HeldFile::open(&link).unwrap().unwrap();
    let held_target = HeldFile::open(&target).unwrap().unwrap();
    assert!(held_link.is_at(&link));
    assert!(!held_link.is_at(&target), "the link was followed");
    assert!(!held_target.is_at(&link), "the link was followed");
    std::fs::remove_file(&target).unwrap();
    assert!(held_link.is_at(&link), "a dangling link is still there");
    assert!(HeldFile::open(&link).unwrap().is_some());
}

/// A socket file that cannot be looked at (here: its directory closed
/// after the check) is an error naming the path, and no `-O exit` is sent
/// to a socket that is not known to be the one the check saw.
#[test]
fn disconnect_sends_no_exit_when_the_socket_file_cannot_be_looked_at() {
    use std::os::unix::fs::PermissionsExt;
    if rustix::process::geteuid().is_root() {
        // root is never refused: there is no such error to make
        return;
    }
    let rt = short_dir();
    let fake = rt.path().join("fake-ssh");
    let h = host();
    let s = ssh_with(&fake.to_string_lossy(), rt.path(), &[]);
    write_script(
        &fake,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> {d}/calls\n\
             case \"$*\" in\n\
             *'-O check'*) chmod 0 {sd}; echo 'Master running (pid=1)' >&2; exit 0 ;;\n\
             esac\nexit 1\n",
            d = rt.path().display(),
            sd = s.socket_dir().display()
        ),
    );
    ensure_private_dir(&s.socket_dir()).unwrap();
    let cp = s.control_path(&h).unwrap();
    std::fs::write(&cp, "").unwrap();
    let r = retry_busy(|| s.disconnect(&h));
    std::fs::set_permissions(s.socket_dir(), std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(
        matches!(&r, Err(SshError::Runtime(m)) if m.contains(&*cp.to_string_lossy())
            && m.contains("Permission denied")),
        "{r:?}"
    );
    let calls = std::fs::read_to_string(rt.path().join("calls")).unwrap();
    assert!(calls.contains("-O check"), "{calls}");
    assert!(!calls.contains("-O exit"), "an exit was sent: {calls}");
    assert!(cp.exists());
}

/// The check's own time limit: `command_timeout_ms`, at most 5 s.
#[test]
fn the_check_timeout_is_the_command_timeout_up_to_five_seconds() {
    let rt = Path::new("/run/u/agent-swarm");
    let with = |ms: u64| {
        Ssh::new(
            &SshConfig {
                command_timeout_ms: ms,
                ..SshConfig::default()
            },
            rt,
        )
        .check_timeout()
    };
    assert_eq!(with(300), Duration::from_millis(300));
    assert_eq!(with(4_999), Duration::from_millis(4_999));
    assert_eq!(with(5_000), CHECK_TIMEOUT_MAX);
    assert_eq!(with(5_001), CHECK_TIMEOUT_MAX);
    assert_eq!(with(600_000), CHECK_TIMEOUT_MAX);
}

/// Empty stdin is sent as an empty stream (the command sees its end at
/// once), and a call without arguments runs the program alone.
#[test]
fn empty_stdin_and_no_arguments_pass_through() {
    let rt = short_dir();
    let fake = rt.path().join("fake-ssh");
    // the remote command line is the last argument; stdin is counted
    write_script(
        &fake,
        "#!/bin/sh\ncase \"$*\" in *'-O check'*) echo 'Master running (pid=1)' >&2; exit 0 ;; esac\n\
         for a; do last=$a; done\nn=$(wc -c)\necho \"[$last] $n\"\n",
    );
    let s = ssh_with(&fake.to_string_lossy(), rt.path(), &[]);
    let h = host();
    ensure_private_dir(&s.socket_dir()).unwrap();
    std::fs::write(s.control_path(&h).unwrap(), "").unwrap();
    let out = retry_busy(|| s.run(&h, &[], Some(b""), None)).unwrap();
    assert_eq!(
        out.stdout.split_whitespace().collect::<Vec<_>>(),
        ["[agent-swarm]", "0"]
    );
    let out = s.run(&h, &["".into()], None, None).unwrap();
    assert_eq!(
        out.stdout.split_whitespace().collect::<Vec<_>>(),
        ["[agent-swarm", "'']", "0"]
    );
}
