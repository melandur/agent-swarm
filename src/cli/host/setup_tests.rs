#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::Cursor;
use std::process::Command;
use std::time::{Duration, Instant};

use super::*;
use crate::core::ssh::Output;

fn ask(input: &str) -> Ask<'static> {
    Ask {
        yes: false,
        input: Box::new(Cursor::new(input.as_bytes().to_vec())),
    }
}

fn remote() -> Remote {
    Remote {
        name: "cluster".into(),
        dest: "me@cluster".into(),
        bin: "agent-swarm".into(),
    }
}

fn out(code: i32, stderr: &str) -> Output {
    Output {
        stdout: String::new(),
        stderr: stderr.into(),
        code: Some(code),
    }
}

#[test]
fn yes_no_answers() {
    assert_eq!(parse_yes_no("", true), Some(true));
    assert_eq!(parse_yes_no("  ", false), Some(false));
    assert_eq!(parse_yes_no("Y", false), Some(true));
    assert_eq!(parse_yes_no("yes", false), Some(true));
    assert_eq!(parse_yes_no("NO", true), Some(false));
    assert_eq!(parse_yes_no("n", true), Some(false));
    assert_eq!(parse_yes_no("ja", true), None);
    assert_eq!(parse_yes_no("yess", true), None);
}

#[test]
fn ask_repeats_until_an_answer_and_takes_defaults() {
    let mut a = ask("maybe\nn\n\n");
    assert!(!a.yes_no("q?", true).unwrap());
    assert!(a.yes_no("q?", true).unwrap());
    // closed input: an error, not a default
    assert!(a.yes_no("q?", true).is_err());

    let mut a = ask("\n\nlab\n");
    assert_eq!(a.line("name", Some("x")).unwrap(), "x");
    // no default: an empty line is asked again
    assert_eq!(a.line("name", None).unwrap(), "lab");
}

#[test]
fn yes_takes_defaults_and_needs_one() {
    let mut a = Ask {
        yes: true,
        input: Box::new(Cursor::new(Vec::new())),
    };
    assert!(a.yes_no("q?", true).unwrap());
    assert!(!a.yes_no("q?", false).unwrap());
    assert_eq!(a.line("dest", Some("lab")).unwrap(), "lab");
    let e = a.line("name", None).unwrap_err().to_string();
    assert!(e.contains("--yes has no answer"), "{e}");
}

#[test]
fn group_answers() {
    assert_eq!(parse_groups("all"), Some(HostGroups::All));
    assert_eq!(parse_groups(" ALL "), Some(HostGroups::All));
    assert_eq!(
        parse_groups("home, -, work ,home"),
        Some(HostGroups::List(vec![
            "home".into(),
            String::new(),
            "work".into()
        ]))
    );
    assert_eq!(
        parse_groups("(ungrouped)"),
        Some(HostGroups::List(vec![String::new()]))
    );
    // "all" among other names is a group of that name
    assert_eq!(
        parse_groups("all, home"),
        Some(HostGroups::List(vec!["all".into(), "home".into()]))
    );
    assert_eq!(parse_groups(""), None);
    assert_eq!(parse_groups(" , ,"), None);
}

#[test]
fn public_keys_are_checked() {
    let k = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIB me@laptop";
    assert_eq!(public_key_line(&format!("\n{k}\n\n")).unwrap(), k);
    assert!(public_key_line("sk-ssh-ed25519@openssh.com AAAA x").is_ok());
    assert!(public_key_line("ecdsa-sha2-nistp256 AAAA").is_ok());
    let e = public_key_line("-----BEGIN OPENSSH PRIVATE KEY-----\nb3Blbn\n").unwrap_err();
    assert!(e.contains("one line"), "{e}");
    let e = public_key_line("-----BEGIN OPENSSH PRIVATE KEY-----").unwrap_err();
    assert!(e.contains("private key"), "{e}");
    assert!(public_key_line("").is_err());
    assert!(public_key_line("ssh-ed25519").is_err());
    assert!(public_key_line("hello world").is_err());
    assert!(public_key_line(&format!("{k}\n{k}")).is_err());
    assert!(public_key_line("ssh-ed25519 AAAA\u{1b}[2J x").is_err());
    // a file with Windows line ends: the CR is not part of the line
    assert_eq!(public_key_line(&format!("{k}\r\n")).unwrap(), k);
    // a multi-line public key format (RFC 4716) is not one line
    assert!(
        public_key_line("---- BEGIN SSH2 PUBLIC KEY ----\nAAAA\n---- END SSH2 PUBLIC KEY ----")
            .is_err()
    );
    // nothing of a file that is no key is shown: it may be a secret
    for text in ["hunter2 token-x", "AKIAIOSFODNN7EXAMPLE x"] {
        let e = public_key_line(text).unwrap_err();
        assert!(e.contains("does not look like a public key"), "{e}");
        assert!(!e.contains("hunter2") && !e.contains("AKIA"), "{e}");
    }
}

/// A key file is read only when it is a file (a FIFO's open would wait
/// for a writer), small, and text.
#[test]
fn a_public_key_file_is_read_with_care() {
    let d = tempfile::tempdir().unwrap();
    let k = "ssh-ed25519 AAAAC3Nza me@laptop";
    let f = d.path().join("k.pub");
    std::fs::write(&f, format!("{k}\n")).unwrap();
    assert_eq!(read_public_key(&f).unwrap().1, k);
    let e = read_public_key(d.path()).unwrap_err().to_string();
    assert!(e.contains("is not a file"), "{e}");
    let fifo = d.path().join("fifo");
    assert!(
        Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    let e = read_public_key(&fifo).unwrap_err().to_string();
    assert!(e.contains("is not a file"), "{e}");
    let big = d.path().join("big.pub");
    std::fs::write(&big, format!("{k} {}\n", "x".repeat(70_000))).unwrap();
    let e = read_public_key(&big).unwrap_err().to_string();
    assert!(e.contains("too large for a public key"), "{e}");
    let bin = d.path().join("bin.pub");
    std::fs::write(&bin, [0xff, 0xfe, 0x00]).unwrap();
    let e = read_public_key(&bin).unwrap_err().to_string();
    assert!(e.contains("it is not text"), "{e}");
    let e = read_public_key(&d.path().join("missing.pub"))
        .unwrap_err()
        .to_string();
    assert!(e.contains("reading"), "{e}");
}

#[test]
fn keys_are_found_pairs_first() {
    let d = tempfile::tempdir().unwrap();
    let p = |n: &str| d.path().join(n);
    assert_eq!(find_key(d.path()), None);
    assert_eq!(find_key(&p("missing")), None);
    // a .pub without its private key: last, offered only when asked
    std::fs::write(p("id_rsa.pub"), "x").unwrap();
    assert_eq!(
        find_key(d.path()),
        Some(KeyFound::LonePublic(p("id_rsa.pub")))
    );
    // a private key without its .pub comes before it
    std::fs::write(p("id_ed25519"), "x").unwrap();
    assert_eq!(
        find_key(d.path()),
        Some(KeyFound::PrivateOnly(p("id_ed25519")))
    );
    // any pair comes before a private key without its .pub
    std::fs::write(p("id_rsa"), "x").unwrap();
    assert_eq!(find_key(d.path()), Some(KeyFound::Public(p("id_rsa.pub"))));
    std::fs::write(p("id_ed25519.pub"), "x").unwrap();
    assert_eq!(
        find_key(d.path()),
        Some(KeyFound::Public(p("id_ed25519.pub")))
    );
    // a directory of that name is no key
    let d = tempfile::tempdir().unwrap();
    std::fs::create_dir(d.path().join("id_ed25519.pub")).unwrap();
    std::fs::create_dir(d.path().join("id_ed25519")).unwrap();
    assert_eq!(find_key(d.path()), None);
}

/// What was found there is offered (and saved as `bin`) only as a plain
/// path: one that shows what it is.
#[test]
fn only_plain_paths_found_there_are_taken() {
    for p in [
        "/usr/local/bin/agent-swarm",
        "~/.local/bin/agent-swarm",
        "/opt/a-b_c.d/agent-swarm",
        "/opt/zürich/agent-swarm",
    ] {
        assert!(plausible_path(p), "{p}");
    }
    let long = format!("/{}", "a".repeat(FOUND_PATH_MAX));
    for p in [
        "",
        "agent-swarm",
        "./agent-swarm",
        "~user/bin/agent-swarm",
        "-x",
        "/a b/agent-swarm",
        "/a\tb",
        "/a\u{1b}[2J",
        "/a\u{7f}",
        // they would show another path than the one saved
        "/a\u{202e}b",
        "/a\u{2066}b",
        "/a\u{200b}b",
        "/a\u{2028}b",
        "/a\u{feff}b",
        "/a\u{00a0}b",
        long.as_str(),
    ] {
        assert!(!plausible_path(p), "{p:?}");
    }
}

/// What ssh said is shown marked as its own, cleaned, ten lines at most.
#[test]
fn what_ssh_said_is_marked() {
    assert_eq!(said(""), "");
    assert_eq!(said("\n  \n"), "");
    assert_eq!(said("a\n\n b \n"), "; ssh said:\n    | a\n    | b");
    assert!(!said("x\u{1b}[2Jy\n").contains('\u{1b}'));
    let many: String = (0..20).map(|i| format!("line {i}\n")).collect();
    assert_eq!(said(&many).matches("\n    | ").count(), 10);
}

/// A login's output is read up to a limit, from both streams; one that
/// prints more is stopped; a program it left running with the pipes open
/// does not keep the setup waiting.
#[test]
fn a_login_is_read_up_to_a_limit() {
    let piped = |c: &mut Command| {
        c.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let c = piped(Command::new("sh").args(["-c", "echo out; echo err >&2; exit 3"]));
    let (st, out, err) = wait_capped(c).unwrap();
    assert_eq!(st.code(), Some(3));
    assert_eq!(
        (out.as_slice(), err.as_slice()),
        (&b"out\n"[..], &b"err\n"[..])
    );

    let c = piped(Command::new("head").args(["-c", "200000", "/dev/zero"]));
    let e = wait_capped(c).unwrap_err().to_string();
    assert!(e.contains("more than 64 KiB"), "{e}");
    let c = piped(Command::new("sh").args(["-c", "head -c 200000 /dev/zero >&2"]));
    let e = wait_capped(c).unwrap_err().to_string();
    assert!(e.contains("more than 64 KiB"), "{e}");

    let d = tempfile::tempdir().unwrap();
    let pid = d.path().join("pid");
    let start = Instant::now();
    let c = piped(
        Command::new("sh")
            .arg("-c")
            .arg("sleep 30 & echo $! > \"$1\"; echo hi")
            .arg("sh")
            .arg(&pid),
    );
    let got = wait_capped(c);
    let took = start.elapsed();
    // (the sleep is ended: no process is left behind)
    let left = std::fs::read_to_string(&pid).unwrap();
    let _ = Command::new("kill").arg(left.trim()).status();
    let (st, out, _) = got.unwrap();
    assert!(st.success());
    assert_eq!(out, b"hi\n");
    assert!(took < Duration::from_secs(5), "{took:?}");
}

#[test]
fn versions_compare_by_their_numbers() {
    use std::cmp::Ordering::{Equal, Greater, Less};
    assert_eq!(compare_versions("0.1.0", "0.2.0"), Some(Less));
    assert_eq!(compare_versions("0.2.0", "0.1.9"), Some(Greater));
    // numbers, not text
    assert_eq!(compare_versions("1.10.0", "1.9.9"), Some(Greater));
    assert_eq!(compare_versions("0.1", "0.1.0"), Some(Equal));
    assert_eq!(compare_versions("0.1.0-dev", "0.1.0"), Some(Equal));
    assert_eq!(compare_versions("v1.2.3", "1.2.3"), Some(Equal));
    assert_eq!(compare_versions(" 2 ", "1.9"), Some(Greater));
    assert_eq!(compare_versions("dev", "0.1.0"), None);
    assert_eq!(compare_versions("0.1.0", ""), None);
    assert_eq!(compare_versions("99999999999999999999999.0", "1.0"), None);
    let ours = env!("CARGO_PKG_VERSION");
    assert!(!older_than_this(ours));
    assert!(older_than_this("0.0.0"));
    assert!(!older_than_this("999.0.0"));
    assert!(!older_than_this("not a version"));
}

#[test]
fn probes_are_read() {
    let r = remote();
    assert_eq!(read_probe(&r, &out(0, "")), Probe::KeyLogin);
    assert_eq!(
        read_probe(&r, &out(255, "Host key verification failed.\n")),
        Probe::UnknownHostKey
    );
    assert_eq!(
        read_probe(
            &r,
            &out(
                255,
                "@ WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED! @\nHost key verification failed.\n"
            )
        ),
        Probe::ChangedHostKey
    );
    assert_eq!(
        read_probe(
            &r,
            &out(
                255,
                "me@cluster: Permission denied (publickey,keyboard-interactive).\n"
            )
        ),
        Probe::NeedsPassword
    );
    match read_probe(
        &r,
        &out(
            255,
            "ssh: Could not resolve hostname cluster: Name or service not known\n",
        ),
    ) {
        Probe::Failed(e) => assert!(e.contains("unreachable"), "{e}"),
        p => panic!("{p:?}"),
    }
    match read_probe(&r, &out(255, "")) {
        Probe::Failed(e) => assert!(e.contains("exit Some(255)"), "{e}"),
        p => panic!("{p:?}"),
    }
    let killed = Output {
        stdout: String::new(),
        stderr: String::new(),
        code: None,
    };
    match read_probe(&r, &killed) {
        Probe::Failed(e) => assert!(e.contains("ended by a signal"), "{e}"),
        p => panic!("{p:?}"),
    }
    match read_probe(&r, &out(1, "")) {
        Probe::Failed(e) => assert!(e.contains("could not run `true`"), "{e}"),
        p => panic!("{p:?}"),
    }
    // logged in past a changed key (`StrictHostKeyChecking no` somewhere),
    // or a revoked one: stopped all the same
    assert_eq!(
        read_probe(
            &r,
            &out(
                0,
                "@ WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED! @\nPassword authentication \
                 is disabled to avoid man-in-the-middle attacks.\n"
            )
        ),
        Probe::ChangedHostKey
    );
    assert_eq!(
        read_probe(
            &r,
            &out(
                255,
                "@ WARNING: REVOKED HOST KEY DETECTED! @\nHost key verification failed.\n"
            )
        ),
        Probe::ChangedHostKey
    );
}

#[test]
fn tools_answers_are_read() {
    let m = install::MARKER;
    let o = format!(
        "Welcome!\n{m}system Linux x86_64\n{m}tmux tmux 3.5a\nnoise {m}claude /home/me/.local/bin/claude\n"
    );
    assert_eq!(
        parse_tools(&o),
        (
            Some("Linux x86_64".into()),
            Some("tmux 3.5a".into()),
            Some("/home/me/.local/bin/claude".into())
        )
    );
    assert_eq!(
        parse_tools(&format!("{m}system Linux aarch64\n{m}tmux\n")),
        (Some("Linux aarch64".into()), Some("tmux".into()), None)
    );
    assert_eq!(parse_tools("system Linux\n"), (None, None, None));
    // escape sequences from the other machine are written out
    let (s, _, _) = parse_tools(&format!("{m}system Li\u{1b}[2Jnux\n"));
    assert!(!s.unwrap().contains('\u{1b}'));
}

/// The scripts contain nothing a single-quoted word would break on, the
/// same rule as `install.rs`.
#[test]
fn scripts_quote_cleanly() {
    for s in [KEY_SCRIPT, TOOLS_SCRIPT] {
        assert!(!s.contains('\''), "{s}");
        assert!(!s.contains('\\'), "{s}");
    }
}

fn run_key_script(home: &Path, key: &str) -> std::process::Output {
    use std::io::Write as _;
    let mut c = Command::new("sh")
        .arg("-c")
        .arg(KEY_SCRIPT)
        .env("HOME", home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(c.stdin.take().unwrap(), "{key}").unwrap();
    c.wait_with_output().unwrap()
}

#[test]
fn the_key_script_adds_a_key_once_with_private_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let k1 = "ssh-ed25519 AAAA1 me@a";
    let k2 = "ssh-ed25519 AAAA2 me@b";
    let o = run_key_script(home.path(), k1);
    assert!(
        String::from_utf8_lossy(&o.stdout).contains("key added"),
        "{o:?}"
    );
    let o = run_key_script(home.path(), k1);
    assert!(
        String::from_utf8_lossy(&o.stdout).contains("key present"),
        "{o:?}"
    );
    let o = run_key_script(home.path(), k2);
    assert!(
        String::from_utf8_lossy(&o.stdout).contains("key added"),
        "{o:?}"
    );
    let f = home.path().join(".ssh/authorized_keys");
    assert_eq!(
        std::fs::read_to_string(&f).unwrap(),
        format!("{k1}\n{k2}\n")
    );
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&f), 0o600);
    assert_eq!(mode(&home.path().join(".ssh")), 0o700);
    // a key that is only part of a line there is not taken as present
    let o = run_key_script(home.path(), "ssh-ed25519 AAAA");
    assert!(
        String::from_utf8_lossy(&o.stdout).contains("key added"),
        "{o:?}"
    );
}

#[test]
fn the_key_script_keeps_a_last_line_without_a_newline_intact() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir(home.path().join(".ssh")).unwrap();
    let f = home.path().join(".ssh/authorized_keys");
    std::fs::write(&f, "ssh-rsa OLD old").unwrap();
    let o = run_key_script(home.path(), "ssh-ed25519 NEW new");
    assert!(
        String::from_utf8_lossy(&o.stdout).contains("key added"),
        "{o:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&f).unwrap(),
        "ssh-rsa OLD old\nssh-ed25519 NEW new\n"
    );
    // with a newline at the end nothing is added before the key
    std::fs::write(&f, "ssh-rsa OLD old\n").unwrap();
    run_key_script(home.path(), "ssh-ed25519 NEW new");
    assert_eq!(
        std::fs::read_to_string(&f).unwrap(),
        "ssh-rsa OLD old\nssh-ed25519 NEW new\n"
    );
}

/// A key already there in another form is found, and the file is left as
/// it is: above all a key restricted by options gets no second,
/// unrestricted line.
#[test]
fn the_key_script_finds_a_key_there_in_another_form() {
    let key = "ssh-ed25519 AAAAC3Nza+/x= me@laptop";
    for there in [
        "from=\"10.0.0.0/8\",no-pty ssh-ed25519 AAAAC3Nza+/x= me@laptop\n",
        "ssh-ed25519 AAAAC3Nza+/x= another comment\n",
        "ssh-ed25519 AAAAC3Nza+/x=\n",
        "ssh-ed25519 AAAAC3Nza+/x= me@laptop\r\n",
        "ssh-ed25519 AAAAC3Nza+/x=\r\n",
        "command=\"echo a b\" ssh-ed25519 AAAAC3Nza+/x= x\n",
        // the last line, without a newline
        "ssh-rsa OTHER o\nssh-ed25519 AAAAC3Nza+/x= me@laptop",
    ] {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join(".ssh")).unwrap();
        let f = home.path().join(".ssh/authorized_keys");
        std::fs::write(&f, there).unwrap();
        let o = run_key_script(home.path(), key);
        assert!(
            String::from_utf8_lossy(&o.stdout).contains("key present"),
            "{there:?}: {o:?}"
        );
        assert_eq!(std::fs::read_to_string(&f).unwrap(), there);
    }
}

/// The words of a line count, whatever separates them: tabs, several
/// blanks, blanks before the line.
#[test]
fn the_key_script_finds_a_key_whatever_the_blanks() {
    let key = "ssh-ed25519 AAAAC3Nza+/x= me@laptop";
    for there in [
        "ssh-ed25519\tAAAAC3Nza+/x= me@laptop\n",
        "ssh-ed25519  AAAAC3Nza+/x=   me@laptop\n",
        "  ssh-ed25519 AAAAC3Nza+/x=\n",
        "\tssh-ed25519\tAAAAC3Nza+/x=\tme\n",
        "no-pty\tssh-ed25519 AAAAC3Nza+/x=\n",
        "no-pty,from=\"10.0.0.1\"  ssh-ed25519\tAAAAC3Nza+/x= x\r\n",
        "ssh-rsa OTHER o\n\n  \nssh-ed25519 AAAAC3Nza+/x= me@laptop\n",
    ] {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join(".ssh")).unwrap();
        let f = home.path().join(".ssh/authorized_keys");
        std::fs::write(&f, there).unwrap();
        let o = run_key_script(home.path(), key);
        assert!(
            String::from_utf8_lossy(&o.stdout).contains("key present"),
            "{there:?}: {o:?}"
        );
        assert_eq!(std::fs::read_to_string(&f).unwrap(), there);
    }
}

/// Copies at the same time each add their key as a line of its own: one
/// write each, never mixed into another's.
#[test]
fn the_key_script_adds_whole_lines_also_at_the_same_time() {
    use std::io::Write as _;
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir(home.path().join(".ssh")).unwrap();
    let f = home.path().join(".ssh/authorized_keys");
    // without a newline at the end: each copy that sees it so writes one
    // before its key
    std::fs::write(&f, "ssh-rsa OLD old").unwrap();
    let keys: Vec<String> = (0..8)
        .map(|i| format!("ssh-ed25519 AAAA{i}{} me@{i}", "Q".repeat(300)))
        .collect();
    let runs: Vec<_> = keys
        .iter()
        .map(|k| {
            let mut c = Command::new("sh")
                .arg("-c")
                .arg(KEY_SCRIPT)
                .env("HOME", home.path())
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            writeln!(c.stdin.take().unwrap(), "{k}").unwrap();
            c
        })
        .collect();
    for c in runs {
        let o = c.wait_with_output().unwrap();
        assert!(o.status.success(), "{o:?}");
    }
    let text = std::fs::read_to_string(&f).unwrap();
    let mut lines: Vec<&str> = text.lines().filter(|l| !l.is_empty()).collect();
    lines.sort_unstable();
    let mut want: Vec<&str> = keys.iter().map(String::as_str).collect();
    want.push("ssh-rsa OLD old");
    want.sort_unstable();
    assert_eq!(lines, want, "{text}");
}

/// Another key is not taken for this one: not one of another type with
/// the same body, not one whose body only starts with this one's, and not
/// a mention in a comment.
#[test]
fn the_key_script_adds_a_key_that_is_only_similar() {
    let key = "ssh-ed25519 AAAAB me";
    for there in [
        "ssh-ed25519 AAAABC other\n",
        "ssh-rsa AAAAB other\n",
        "ssh-rsa XYZ says ssh-ed25519AAAAB\n",
        "ssh-ed25519\tAAAABC other\n",
        // sshd skips only blanks after the body
        "ssh-ed25519 AAAAB\u{1}\n",
        "ssh-ed25519 AAAAB\rjunk\n",
        // commented out: sshd ignores it, so the key is not there
        "# ssh-ed25519 AAAAB\n",
        "  #ssh-ed25519 AAAAB me\n",
        "\t#\tssh-ed25519 AAAAB me\n",
    ] {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join(".ssh")).unwrap();
        let f = home.path().join(".ssh/authorized_keys");
        std::fs::write(&f, there).unwrap();
        let o = run_key_script(home.path(), key);
        let said = String::from_utf8_lossy(&o.stdout).into_owned();
        assert!(said.contains("key added"), "{there:?}: {o:?}");
        assert_eq!(
            std::fs::read_to_string(&f).unwrap(),
            format!("{there}{key}\n")
        );
    }
}

/// Characters a shell would expand are only text: no file name expansion
/// (`*` in a comment), no command.
#[test]
fn the_key_script_takes_the_key_as_text() {
    let home = tempfile::tempdir().unwrap();
    std::fs::write(home.path().join("decoy"), "").unwrap();
    let key = "ssh-ed25519 AAAAQ * $(touch pwned) `touch pwned2`";
    let o = run_key_script(home.path(), key);
    assert!(
        String::from_utf8_lossy(&o.stdout).contains("key added"),
        "{o:?}"
    );
    let o = run_key_script(home.path(), key);
    assert!(
        String::from_utf8_lossy(&o.stdout).contains("key present"),
        "{o:?}"
    );
    assert_eq!(
        std::fs::read_to_string(home.path().join(".ssh/authorized_keys")).unwrap(),
        format!("{key}\n")
    );
    assert!(!home.path().join("pwned").exists());
    assert!(!home.path().join("pwned2").exists());
    assert!(!home.path().join(".ssh/pwned").exists());
}

#[test]
fn the_key_script_refuses_input_that_is_no_key_line() {
    for input in ["", "   ", "ssh-ed25519"] {
        let home = tempfile::tempdir().unwrap();
        let o = run_key_script(home.path(), input);
        assert_eq!(o.status.code(), Some(2), "{input:?}: {o:?}");
        assert!(!home.path().join(".ssh/authorized_keys").exists());
    }
}

/// An existing `~/.ssh` and `authorized_keys` keep their permissions; new
/// ones are owner-only whatever the umask was.
#[test]
fn the_key_script_keeps_existing_permissions() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let ssh = home.path().join(".ssh");
    std::fs::create_dir(&ssh).unwrap();
    std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o750)).unwrap();
    let f = ssh.join("authorized_keys");
    std::fs::write(&f, "").unwrap();
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o640)).unwrap();
    let o = run_key_script(home.path(), "ssh-ed25519 AAAA me");
    assert!(o.status.success(), "{o:?}");
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&ssh), 0o750);
    assert_eq!(mode(&f), 0o640);
    // an empty file gets no empty line before the key
    assert_eq!(
        std::fs::read_to_string(&f).unwrap(),
        "ssh-ed25519 AAAA me\n"
    );
}

#[test]
fn the_tools_script_reports_what_is_on_the_path() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path();
    let script = |name: &str, body: &str| {
        let p = bin.join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    for t in ["uname", "cat"] {
        if let Some(p) = ["/usr/bin", "/bin"]
            .iter()
            .map(|d| Path::new(d).join(t))
            .find(|p| p.exists())
        {
            std::os::unix::fs::symlink(p, bin.join(t)).unwrap();
        }
    }
    let run = || {
        let o = Command::new("/bin/sh")
            .arg("-c")
            .arg(TOOLS_SCRIPT)
            .env("PATH", bin)
            .output()
            .unwrap();
        parse_tools(&String::from_utf8_lossy(&o.stdout))
    };
    let (sys, tmux, claude) = run();
    assert!(sys.is_some());
    assert_eq!((tmux, claude), (None, None));
    script("tmux", "echo tmux 3.4");
    script("claude", "exit 0");
    let (_, tmux, claude) = run();
    assert_eq!(tmux.as_deref(), Some("tmux 3.4"));
    assert_eq!(
        claude,
        Some(bin.join("claude").to_string_lossy().into_owned())
    );
}
