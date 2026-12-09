#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::Write as _;
use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};

use super::*;

/// What the local `cksum` program prints for `data` on stdin.
fn system_cksum(data: &[u8]) -> (u32, u64) {
    let mut child = Command::new("cksum")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut pipe = child.stdin.take().unwrap();
    let owned = data.to_vec();
    let writer = std::thread::spawn(move || pipe.write_all(&owned));
    let out = child.wait_with_output().unwrap();
    writer.join().unwrap().unwrap();
    assert!(out.status.success());
    parse_cksum(&String::from_utf8_lossy(&out.stdout)).unwrap()
}

/// Deterministic bytes (an LCG), so a failure can be reproduced.
fn bytes(n: usize, seed: u32) -> Vec<u8> {
    let mut x = seed;
    (0..n)
        .map(|_| {
            x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (x >> 16) as u8
        })
        .collect()
}

#[test]
fn cksum_is_the_posix_one() {
    // known values
    assert_eq!(cksum(b""), (4_294_967_295, 0));
    assert_eq!(cksum(b"a"), (1_220_704_766, 1));
    // against the cksum program: the length bytes change at 256, 65536, ...
    for n in [
        0, 1, 2, 3, 255, 256, 257, 4096, 65_535, 65_536, 65_537, 300_001,
    ] {
        let d = bytes(n, n as u32 + 7);
        if cfg!(target_os = "linux") {
            assert_eq!(cksum(&d), system_cksum(&d), "{n} bytes");
        }
        assert_eq!(cksum(&d).1, n as u64);
    }
    // every byte value, and a single changed bit changes it
    let all: Vec<u8> = (0..=255).collect();
    assert_eq!(cksum(&all), system_cksum(&all));
    let mut flipped = all.clone();
    flipped[100] ^= 1;
    assert_ne!(cksum(&flipped).0, cksum(&all).0);
}

#[test]
fn cksum_output_is_read_leniently() {
    assert_eq!(parse_cksum("4294967295 0\n"), Some((4_294_967_295, 0)));
    assert_eq!(parse_cksum("  12 34 file name\n"), Some((12, 34)));
    for bad in [
        "",
        "12",
        "x 1",
        "12 -1",
        "4294967296 1",
        "cksum: x: No such file",
    ] {
        assert_eq!(parse_cksum(bad), None, "{bad:?}");
    }
}

/// An ELF header (the first 20 bytes matter).
fn elf(class: u8, data: u8, machine: u16) -> Vec<u8> {
    let mut h = vec![0x7f, b'E', b'L', b'F', class, data, 1, 0];
    h.resize(16, 0);
    h.extend_from_slice(&[2, 0]); // e_type
    if data == 2 {
        h.extend_from_slice(&machine.to_be_bytes());
    } else {
        h.extend_from_slice(&machine.to_le_bytes());
    }
    h.resize(64, 0);
    h
}

#[test]
fn the_elf_header_tells_the_machine_type() {
    assert_eq!(
        elf_id(&elf(2, 1, 62)),
        Some(ElfId {
            class64: true,
            machine: EM_X86_64
        })
    );
    assert_eq!(
        elf_id(&elf(2, 1, 183)),
        Some(ElfId {
            class64: true,
            machine: EM_AARCH64
        })
    );
    // big-endian and 32-bit
    assert_eq!(
        elf_id(&elf(2, 2, 22)),
        Some(ElfId {
            class64: true,
            machine: 22
        })
    );
    assert_eq!(
        elf_id(&elf(1, 1, 3)),
        Some(ElfId {
            class64: false,
            machine: 3
        })
    );
    // not ELF, too short, malformed
    assert_eq!(elf_id(b""), None);
    assert_eq!(elf_id(b"#!/bin/sh\necho hi\n"), None);
    assert_eq!(elf_id(&elf(2, 1, 62)[..19]), None);
    assert_eq!(elf_id(&elf(3, 1, 62)), None, "bad class");
    assert_eq!(elf_id(&elf(2, 0, 62)), None, "bad data encoding");
    // this test binary itself: the machine it runs on
    let me = std::fs::read("/proc/self/exe").unwrap();
    let id = elf_id(&me).unwrap();
    let t = Target::from_uname("Linux", std::env::consts::ARCH);
    if let Some(t) = t {
        assert_eq!(id.machine, t.elf_machine());
        assert!(id.class64);
    }
    assert_eq!(
        elf_machine_name(elf_id(&elf(2, 1, 183)).unwrap()),
        "aarch64"
    );
    assert_eq!(
        elf_machine_name(elf_id(&elf(1, 1, 40)).unwrap()),
        "arm (32-bit)"
    );
    assert_eq!(
        elf_machine_name(elf_id(&elf(2, 1, 9999)).unwrap()),
        "ELF machine 9999"
    );
}

#[test]
fn targets_from_uname() {
    assert_eq!(Target::from_uname("Linux", "x86_64"), Some(Target::X86_64));
    assert_eq!(Target::from_uname("Linux", "amd64"), Some(Target::X86_64));
    assert_eq!(
        Target::from_uname("Linux", "aarch64"),
        Some(Target::Aarch64)
    );
    assert_eq!(Target::from_uname("Linux", "arm64"), Some(Target::Aarch64));
    for (k, m) in [
        ("Linux", "armv7l"),
        ("Linux", "riscv64"),
        ("Linux", ""),
        ("Darwin", "arm64"),
        ("FreeBSD", "amd64"),
        ("", "x86_64"),
        ("linux", "x86_64"),
    ] {
        assert_eq!(Target::from_uname(k, m), None, "{k} {m}");
    }
    assert_eq!(
        Target::X86_64.file_name(),
        "agent-swarm-x86_64-unknown-linux-musl"
    );
    assert_eq!(
        Target::Aarch64.file_name(),
        "agent-swarm-aarch64-unknown-linux-musl"
    );
    assert_eq!(Target::Aarch64.elf_machine(), 183);
    // this build
    assert!(same_as_this_build(
        if cfg!(target_os = "linux") {
            "Linux"
        } else {
            "?"
        },
        std::env::consts::ARCH
    ));
    assert!(!same_as_this_build("Darwin", std::env::consts::ARCH));
    assert!(!same_as_this_build("Linux", "sparc64"));
    if cfg!(target_arch = "x86_64") {
        assert!(same_as_this_build("Linux", "amd64"));
    }
}

#[test]
fn the_probe_answer_is_only_its_marked_lines() {
    let out = "Welcome!\nkernel Haiku\n@agent-swarm-install@ kernel Linux\n\
               @agent-swarm-install@ machine aarch64\r\n\
               greeting without newline @agent-swarm-install@ home /home/me\n\
               @agent-swarm-install@ found /usr/bin/agent-swarm\n";
    assert_eq!(
        parse_probe(out).unwrap(),
        Platform {
            kernel: "Linux".into(),
            machine: "aarch64".into(),
            home: "/home/me".into(),
            found: Some("/usr/bin/agent-swarm".into()),
        }
    );
    // a builtin or alias is not a path
    let out = "@agent-swarm-install@ kernel Linux\n@agent-swarm-install@ machine x86_64\n\
               @agent-swarm-install@ home /h\n@agent-swarm-install@ found agent-swarm\n";
    assert_eq!(parse_probe(out).unwrap().found, None);
    // empty home: kept empty (destination() says so when it needs it)
    let out = "@agent-swarm-install@ kernel Linux\n@agent-swarm-install@ machine x86_64\n\
               @agent-swarm-install@ home\n";
    let p = parse_probe(out).unwrap();
    assert_eq!(p.home, "");
    assert_eq!(p.describe(), "Linux x86_64");
    // nothing marked, or half of it
    let e = parse_probe("Linux\nx86_64\n").unwrap_err();
    assert!(e.contains("no answer to `uname"), "{e}");
    assert!(parse_probe("").is_err());
    assert!(parse_probe("@agent-swarm-install@ kernel Linux\n").is_err());
    // a hostile answer is shown cleaned
    let e = parse_probe("\u{1b}[2J").unwrap_err();
    assert!(!e.contains('\u{1b}'), "{e}");
}

#[test]
fn the_scripts_read_the_same_in_fish() {
    for s in [
        PROBE_SCRIPT,
        STATE_SCRIPT,
        OLD_VERSION_SCRIPT,
        SEND_SCRIPT,
        CHMOD_SCRIPT,
        REMOVE_SCRIPT,
        RUN_CHECK_SCRIPT,
        LOOK_SCRIPT,
        REPLACE_SCRIPT,
    ] {
        assert!(!s.contains('\'') && !s.contains('\\'), "{s}");
    }
    let l = script_line(CHMOD_SCRIPT, &["/a b/it's"]);
    assert_eq!(l, "sh -c 'chmod 755 \"$1\"' agent-swarm '/a b/it'\\''s'");
}

/// Run a script here with `sh`, the way the remote shell runs it.
fn sh(script: &str, args: &[&str], stdin: &[u8]) -> (String, i32) {
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(script)
        .arg("agent-swarm")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut pipe = child.stdin.take().unwrap();
    pipe.write_all(stdin).unwrap();
    drop(pipe);
    let out = child.wait_with_output().unwrap();
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        out.status.code().unwrap_or(-1),
    )
}

#[test]
fn the_scripts_do_what_they_say_here() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path().to_string_lossy().into_owned();
    // probe: a path is never looked up; a bare name is
    let (out, rc) = sh(PROBE_SCRIPT, &["/x/agent-swarm"], b"");
    assert_eq!(rc, 0);
    let p = parse_probe(&out).unwrap();
    assert_eq!(p.found, None);
    assert!(same_as_this_build(&p.kernel, &p.machine));
    let (out, _) = sh(PROBE_SCRIPT, &["sh"], b"");
    assert!(parse_probe(&out).unwrap().found.unwrap().ends_with("/sh"));
    let (out, _) = sh(PROBE_SCRIPT, &["no-such-program-anywhere-xyz"], b"");
    assert_eq!(parse_probe(&out).unwrap().found, None);

    // state: nothing, a directory
    let target = format!("{d}/sub/agent-swarm");
    let (out, _) = sh(STATE_SCRIPT, &[&target], b"");
    assert_eq!(parse_present(&out, &target), Ok(Present::Nothing));
    let (out, _) = sh(STATE_SCRIPT, &[&d], b"");
    assert!(
        parse_present(&out, &d)
            .unwrap_err()
            .contains("not a regular file")
    );

    // send: the directory created, the file written (not executable), its sum
    let data = bytes(70_000, 3);
    let tmp = temp_path(&target);
    let sub = format!("{d}/sub");
    let (out, rc) = sh_send(
        &send_args(&tmp, &sub, &sub, "agent-swarm", cksum(&data)),
        &data,
    );
    assert_eq!(rc, 0);
    assert_eq!(
        last(&marked(&out), "sum").and_then(parse_cksum),
        Some(cksum(&data))
    );
    assert_eq!(std::fs::read(&tmp).unwrap(), data);
    assert_eq!(mode_of(&tmp) & 0o111, 0);
    let (_, rc) = sh(CHMOD_SCRIPT, &[&tmp], b"");
    assert_eq!(rc, 0);
    assert_eq!(mode_of(&tmp), 0o755);
    // the directory is not there and not created: nothing written
    let none = format!("{d}/none");
    let (_, rc) = sh_send(
        &send_args(
            &format!("{none}/x.agent-swarm-new.1"),
            "",
            &none,
            "x",
            cksum(b"abc"),
        ),
        b"abc",
    );
    assert_ne!(rc, 0);
    assert!(!std::path::Path::new(&none).exists());

    // replace, then the state of a file that answers `version`
    std::fs::write(&tmp, "[ \"$1\" = version ] && echo 'agent-swarm 7.7.7'\n").unwrap();
    let (_, rc) = sh(REPLACE_SCRIPT, &[&tmp, &target], b"");
    assert_eq!(rc, 0);
    assert!(!std::path::Path::new(&tmp).exists());
    let (out, _) = sh(STATE_SCRIPT, &[&target], b"");
    let want = cksum(&std::fs::read(&target).unwrap());
    assert_eq!(
        parse_present(&out, &target),
        Ok(Present::File {
            sum: want,
            script: false,
            executable: true
        })
    );
    let (out, _) = sh(OLD_VERSION_SCRIPT, &[&target], b"");
    assert_eq!(parse_old_version(&out), Ok("7.7.7".into()));
    // a file that is no agent-swarm: no version. sh runs it as a script, so
    // its text must not name a program (`plain` is one: a text editor)
    std::fs::write(&target, ": plain text\n").unwrap();
    let (out, _) = sh(OLD_VERSION_SCRIPT, &[&target], b"");
    assert_eq!(parse_old_version(&out), Err(OldUnknown::NoAnswer));
    // not executable; a script; a link
    let (out, _) = sh(STATE_SCRIPT, &[&target], b"");
    assert!(matches!(
        parse_present(&out, &target),
        Ok(Present::File {
            script: false,
            executable: true,
            ..
        })
    ));
    std::fs::write(&target, "#!/bin/sh\necho hi\n").unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
    let (out, _) = sh(STATE_SCRIPT, &[&target], b"");
    assert!(matches!(
        parse_present(&out, &target),
        Ok(Present::File {
            script: true,
            executable: false,
            ..
        })
    ));
    let link = format!("{d}/link");
    std::os::unix::fs::symlink("/some/where else", &link).unwrap();
    let (out, _) = sh(STATE_SCRIPT, &[&link], b"");
    assert_eq!(
        parse_present(&out, &link),
        Ok(Present::Link("/some/where else".into()))
    );
    // remove: it says so only when something was there
    let (out, rc) = sh(REMOVE_SCRIPT, &[&target], b"");
    assert_eq!(rc, 0);
    assert!(last(&marked(&out), "removed").is_some(), "{out}");
    assert!(!std::path::Path::new(&target).exists());
    let (out, rc) = sh(REMOVE_SCRIPT, &[&target], b"");
    assert_eq!(rc, 0, "removing what is gone is fine");
    assert!(last(&marked(&out), "removed").is_none(), "{out}");
}

/// Run the remove script with `sh`, with `rm` on its `PATH` replaced by
/// the shell script `fake_rm` (the real one stays reachable through the
/// original `PATH` as `$REAL_PATH`): its stdout, stderr and exit. The
/// fake is written by a child process, so no file descriptor open for
/// writing is in this (threaded) process when it is run (ETXTBSY).
fn remove_with_rm(target: &str, fake_rm: &str) -> (String, String, i32) {
    let bin = tempfile::tempdir().unwrap();
    let rm = bin.path().join("rm");
    let ok = Command::new("sh")
        .args(["-c", "printf \"%s\" \"$2\" > \"$1\" && chmod 755 \"$1\""])
        .arg("write")
        .arg(&rm)
        .arg(format!("#!/bin/sh\n{fake_rm}"))
        .status()
        .unwrap()
        .success();
    assert!(ok);
    let real_path = "/usr/bin:/bin";
    let out = Command::new("sh")
        .args(["-c", REMOVE_SCRIPT, "agent-swarm", target])
        .env("PATH", format!("{}:{real_path}", bin.path().display()))
        .env("REAL_PATH", real_path)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code().unwrap_or(-1),
    )
}

/// Review finding (third round) 1: `removed` means this call unlinked the
/// new file. When a `mv` still on its way renames it between the
/// existence test and the unlink, nothing was removed here and the target
/// may be the new file: no `removed`, exit 0 (and no error text of `rm`);
/// the failed install then says the target's state is not known. An `rm`
/// that fails with the file still there is exit 1 with its reason.
#[test]
fn the_remove_script_says_removed_only_when_it_unlinked_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let tmp = dir.path().join("as.agent-swarm-new.1-ab");
    let tmp = tmp.to_string_lossy().into_owned();
    let real_rm = "PATH=$REAL_PATH exec rm \"$@\"\n";
    // the late `mv`: it renames the file away just before `rm` runs
    let late_mv = format!("for a in \"$@\"; do f=$a; done; mv \"$f\" \"$f.moved\"; {real_rm}");
    std::fs::write(&tmp, "new").unwrap();
    let (out, err, rc) = remove_with_rm(&tmp, &late_mv);
    assert_eq!(rc, 0, "{out}{err}");
    assert!(last(&marked(&out), "removed").is_none(), "{out}");
    assert_eq!(err, "", "the vanished file is no error");
    assert_eq!(std::fs::read(format!("{tmp}.moved")).unwrap(), b"new");
    // what the failed install says for that answer
    let new_file = new_file_after_remove(Ok(out));
    assert_eq!(new_file, NewFile::NoneLeft);
    let plat = Platform {
        kernel: "Linux".into(),
        machine: "x86_64".into(),
        home: "/h".into(),
        found: None,
    };
    let old = Present::File {
        sum: (1, 2),
        script: false,
        executable: true,
    };
    let unsettled = Failure {
        rename_unsettled: true,
        ..Failure::new("renaming the new file: timed out".into())
    };
    let t = failure_text(
        "box", &plat, &tmp, "~/bin/as", &old, "/src/as", unsettled, new_file,
    );
    assert!(
        t.contains("whether ~/bin/as was replaced is not known"),
        "{t}"
    );
    assert!(!t.contains("unchanged"), "{t}");
    assert!(t.ends_with("no new file was left"), "{t}");

    // an `rm` that fails and leaves the file: exit 1 with why
    std::fs::write(&tmp, "new").unwrap();
    let (out, err, rc) = remove_with_rm(
        &tmp,
        "echo \"rm: cannot remove: Permission denied\" >&2; exit 1\n",
    );
    assert_eq!(rc, 1, "{out}{err}");
    assert!(last(&marked(&out), "removed").is_none(), "{out}");
    assert!(err.contains("Permission denied"), "{err}");
    assert!(std::path::Path::new(&tmp).exists());
    // the real `rm`: removed, and said so; nothing there: no word
    let (out, err, rc) = remove_with_rm(&tmp, real_rm);
    assert_eq!((rc, err.as_str()), (0, ""), "{out}");
    assert!(last(&marked(&out), "removed").is_some(), "{out}");
    assert!(!std::path::Path::new(&tmp).exists());
    assert_eq!(new_file_after_remove(Ok(out)), NewFile::Removed);
    let (out, err, rc) = remove_with_rm(&tmp, real_rm);
    assert_eq!((rc, err.as_str()), (0, ""), "{out}");
    assert!(last(&marked(&out), "removed").is_none(), "{out}");
    // a file without write permission is removed without a question
    // (`rm` asks only with a terminal on stdin; the script's never is one)
    std::fs::write(&tmp, "new").unwrap();
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o444)).unwrap();
    let (out, err, rc) = remove_with_rm(&tmp, real_rm);
    assert_eq!((rc, err.as_str()), (0, ""), "{out}");
    assert!(last(&marked(&out), "removed").is_some(), "{out}");
    assert!(!std::path::Path::new(&tmp).exists());
    // a failed call of the script
    assert_eq!(
        new_file_after_remove(Err("e".into())),
        NewFile::MaybeLeft("e".into())
    );
}

/// Run a script with bash whose `echo` expands backslashes as dash's does
/// (`xpg_echo`), with `env` set for it.
fn sh_dash_echo(script: &str, args: &[&str], env: &[(&str, &str)]) -> (String, i32) {
    let out = Command::new("bash")
        .arg("-c")
        .arg(format!("shopt -s xpg_echo; {script}"))
        .arg("agent-swarm")
        .args(args)
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .unwrap();
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        out.status.code().unwrap_or(-1),
    )
}

/// Values from the other machine arrive unchanged where `sh` is dash,
/// whose `echo` expands backslashes (`\t`, and `\c` that cuts the rest).
#[test]
fn values_with_a_backslash_arrive_unchanged_where_echo_expands_them() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path().to_string_lossy().into_owned();
    // a home, and a bare name found in a directory with `\c` in its name
    let odd = format!("{d}/x\\cy");
    std::fs::create_dir(&odd).unwrap();
    let prog = format!("{odd}/as-odd-prog");
    std::fs::write(&prog, "exit 0\n").unwrap();
    std::fs::set_permissions(&prog, std::fs::Permissions::from_mode(0o755)).unwrap();
    let (out, rc) = sh_dash_echo(
        PROBE_SCRIPT,
        &["as-odd-prog"],
        &[
            ("HOME", "/home/a\\tb"),
            ("PATH", &format!("{odd}:/usr/bin:/bin")),
        ],
    );
    assert_eq!(rc, 0, "{out}");
    let p = parse_probe(&out).unwrap();
    assert_eq!(p.home, "/home/a\\tb", "{out:?}");
    assert_eq!(p.found.as_deref(), Some(prog.as_str()), "{out:?}");
    // a link whose target has a backslash
    let link = format!("{d}/link");
    std::os::unix::fs::symlink("/some/a\\cb\\tc", &link).unwrap();
    let (out, _) = sh_dash_echo(STATE_SCRIPT, &[&link], &[]);
    assert_eq!(
        parse_present(&out, &link),
        Ok(Present::Link("/some/a\\cb\\tc".into())),
        "{out:?}"
    );
    // the old file's version line
    let f = format!("{d}/old");
    std::fs::write(&f, "printf '%s\\n' 'agent-swarm 1\\c2'\n").unwrap();
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut tries = 0;
    let out = loop {
        let (out, _) = sh_dash_echo(OLD_VERSION_SCRIPT, &[&f], &[]);
        // ETXTBSY while another test thread forks: no answer, try again
        tries += 1;
        if parse_old_version(&out).is_ok() || tries > 50 {
            break out;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    assert_eq!(parse_old_version(&out).as_deref(), Ok("1\\c2"), "{out:?}");
}

#[test]
fn the_state_answer() {
    let m = "@agent-swarm-install@ ";
    assert_eq!(
        parse_present(&format!("hi\n{m}none\n"), "/x"),
        Ok(Present::Nothing)
    );
    assert_eq!(
        parse_present(&format!("{m}sum 1 2\n{m}exec\n"), "/x"),
        Ok(Present::File {
            sum: (1, 2),
            script: false,
            executable: true
        })
    );
    assert_eq!(
        parse_present(&format!("{m}sum 1 2\n{m}script\n"), "/x"),
        Ok(Present::File {
            sum: (1, 2),
            script: true,
            executable: false
        })
    );
    // a link, as `readlink` says it and as `ls -ld` does
    assert_eq!(
        parse_present(&format!("{m}link /nix/store/a b/agent-swarm\n"), "/x"),
        Ok(Present::Link("/nix/store/a b/agent-swarm".into()))
    );
    assert_eq!(
        parse_present(
            &format!("{m}link lrwxrwxrwx 1 me me 6 Dec  3 18:10 /h/x -> ../b/x\n"),
            "/h/x"
        ),
        Ok(Present::Link("../b/x".into()))
    );
    assert!(parse_present("", "/x").unwrap_err().contains("no checksum"));
    assert!(parse_present(&format!("{m}sum x\n"), "/x").is_err());
    assert!(parse_present(&format!("{m}notfile\n"), "/x").is_err());
    // the old version
    assert_eq!(
        parse_old_version(&format!("{m}old agent-swarm 0.1.0\n")),
        Ok("0.1.0".into())
    );
    // nothing printed, or no line at all: no answer
    for none in [
        "",
        "Welcome\n",
        &format!("{m}old\n"),
        &format!("{m}old   \r\n"),
    ] {
        assert_eq!(
            parse_old_version(none),
            Err(OldUnknown::NoAnswer),
            "{none:?}"
        );
    }
    // an answer, but not agent-swarm's
    for other in [
        &format!("{m}old something else\n"),
        &format!("{m}old agent-swarm\n"),
        &format!("{m}old agent-swarmx 1\n"),
    ] {
        assert_eq!(
            parse_old_version(other),
            Err(OldUnknown::NotAgentSwarm),
            "{other:?}"
        );
    }
    assert!(
        !parse_old_version(&format!("{m}old agent-swarm 1\u{1b}[2J\n"))
            .unwrap()
            .contains('\u{1b}')
    );
}

#[test]
fn where_it_goes() {
    let d = |bin: &str, home: &str, found: Option<&str>| destination(bin, home, found);
    // a path: used as it is
    assert_eq!(
        d("/opt/as/agent-swarm", "/home/me", Some("/usr/bin/x")),
        Ok(Destination {
            path: "/opt/as/agent-swarm".into(),
            create_dir: None,
            placed: Placed::Configured
        })
    );
    // ~/ is that machine's home (a trailing slash in HOME does not matter)
    for home in ["/home/me", "/home/me/"] {
        assert_eq!(
            d("~/bin/agent-swarm", home, None).unwrap().path,
            "/home/me/bin/agent-swarm"
        );
    }
    // relative: to the home, where ssh starts commands
    assert_eq!(
        d("bin/agent-swarm", "/home/me", None).unwrap().path,
        "/home/me/bin/agent-swarm"
    );
    // a bare name: where its shell finds it, else ~/.local/bin
    assert_eq!(
        d(
            "agent-swarm",
            "/home/me",
            Some("/usr/local/bin/agent-swarm")
        ),
        Ok(Destination {
            path: "/usr/local/bin/agent-swarm".into(),
            create_dir: None,
            placed: Placed::Found
        })
    );
    assert_eq!(
        d("agent-swarm", "/home/me", None),
        Ok(Destination {
            path: "/home/me/.local/bin/agent-swarm".into(),
            create_dir: Some("/home/me/.local/bin".into()),
            placed: Placed::Default
        })
    );
    assert_eq!(
        d("as2", "/", None).unwrap().path,
        "/.local/bin/as2",
        "home is /"
    );
    // a relative find does not count
    assert_eq!(d("as", "/h", Some("as")).unwrap().placed, Placed::Default);
    // refused
    for (bin, home) in [
        ("~/x", ""),
        ("~/x", "relative"),
        ("agent-swarm", ""),
        ("~other/bin/x", "/h"),
        ("/opt/", "/h"),
        ("~", "/h"),
        ("", "/h"),
        ("..", "/h"),
    ] {
        assert!(d(bin, home, None).is_err(), "{bin:?} {home:?}");
    }
}

/// Review finding (third round) 5: the `bin` an install writes into the
/// configuration (the target as shown, `tilde` of where it went) is an
/// absolute or `~/` path, so it never starts with `-`, also for a file
/// whose name does, and the configuration accepts it.
#[test]
fn the_bin_an_install_writes_never_starts_with_a_dash() {
    for bin in ["./-x", "sub/-x", "~/-x", "/-x", "agent-swarm", "x-"] {
        for home in ["/home/me", "/home/me/", "/"] {
            for found in [None, Some("/usr/bin/-x"), Some("-x")] {
                let Ok(dest) = destination(bin, home, found) else {
                    continue;
                };
                let shown = tilde(&dest.path, home);
                assert!(
                    shown.starts_with('/') || shown.starts_with("~/"),
                    "{bin:?} {home:?} {found:?}: {shown}"
                );
                let text = format!("[hosts.h]\nbin = {shown:?}\n");
                crate::core::Config::parse(&text).unwrap_or_else(|e| panic!("{text}: {e}"));
            }
        }
    }
}

#[test]
fn paths_under_home_are_shown_with_a_tilde() {
    assert_eq!(
        tilde("/home/me/.local/bin/as", "/home/me"),
        "~/.local/bin/as"
    );
    assert_eq!(
        tilde("/home/me/.local/bin/as", "/home/me/"),
        "~/.local/bin/as"
    );
    assert_eq!(tilde("/home/meow/as", "/home/me"), "/home/meow/as");
    assert_eq!(tilde("/home/me", "/home/me"), "/home/me");
    assert_eq!(tilde("/usr/bin/as", "/home/me"), "/usr/bin/as");
    assert_eq!(tilde("/x/as", ""), "/x/as");
    assert_eq!(tilde("/x/as", "/"), "/x/as");
}

#[test]
fn which_file_is_sent() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("my-build");
    std::fs::write(&file, "x").unwrap();
    let rel = dir.path().join("rel");
    std::fs::create_dir(&rel).unwrap();
    let x86 = rel.join("agent-swarm-x86_64-unknown-linux-musl");
    let arm = rel.join("agent-swarm-aarch64-unknown-linux-musl");
    std::fs::write(&x86, "x").unwrap();
    std::fs::write(&arm, "a").unwrap();
    let here = (
        if cfg!(target_os = "linux") {
            "Linux"
        } else {
            "?"
        },
        std::env::consts::ARCH,
    );

    // a file: that file, whatever the machine
    let s = choose_source(Some(&file), "n", "Darwin", "arm64").unwrap();
    assert_eq!(
        s,
        Source {
            path: file.clone(),
            own: false
        }
    );
    // a directory: the file for that machine; one directory, both kinds
    assert_eq!(
        choose_source(Some(&rel), "n", "Linux", "x86_64")
            .unwrap()
            .path,
        x86
    );
    assert_eq!(
        choose_source(Some(&rel), "n", "Linux", "arm64")
            .unwrap()
            .path,
        arm
    );
    std::fs::remove_file(&arm).unwrap();
    let e = choose_source(Some(&rel), "n", "Linux", "aarch64").unwrap_err();
    assert!(
        e.contains("has no agent-swarm-aarch64-unknown-linux-musl"),
        "{e}"
    );
    let e = choose_source(Some(&rel), "n", "Linux", "armv7l").unwrap_err();
    assert!(
        e.contains("no release build") && e.contains("--from <file>"),
        "{e}"
    );
    // missing
    let e = choose_source(Some(&dir.path().join("gone")), "n", "Linux", "x86_64").unwrap_err();
    assert!(e.contains("no such file"), "{e}");
    // no --from: this program, only for its own kind of machine
    let s = choose_source(None, "n", here.0, here.1).unwrap();
    assert!(s.own);
    assert!(std::fs::metadata(&s.path).unwrap().len() > 0);
    let other = if cfg!(target_arch = "aarch64") {
        "x86_64"
    } else {
        "aarch64"
    };
    let e = choose_source(None, "nugget", "Linux", other).unwrap_err();
    let want = Target::from_uname("Linux", other).unwrap().file_name();
    assert!(
        e.contains(&format!("nugget is Linux {other}"))
            && e.contains(&want)
            && e.contains("--from"),
        "{e}"
    );
    let e = choose_source(None, "mac", "Darwin", "arm64").unwrap_err();
    assert!(e.contains("no release build for Darwin arm64"), "{e}");
}

#[test]
fn an_elf_program_for_another_machine_is_refused() {
    let f = std::path::Path::new("/tmp/f");
    // the right one, and anything that is not ELF, pass
    assert!(refuse_other_machine(&elf(2, 1, 62), f, "n", "Linux", "x86_64").is_ok());
    assert!(refuse_other_machine(&elf(2, 1, 183), f, "n", "Linux", "arm64").is_ok());
    assert!(refuse_other_machine(b"#!/bin/sh\n", f, "n", "Linux", "x86_64").is_ok());
    assert!(refuse_other_machine(b"", f, "n", "Linux", "x86_64").is_ok());
    // a machine without a known target: the run check decides
    assert!(refuse_other_machine(&elf(2, 1, 62), f, "n", "Linux", "armv7l").is_ok());
    // another machine type, or 32-bit
    let e = refuse_other_machine(&elf(2, 1, 183), f, "nugget", "Linux", "x86_64").unwrap_err();
    assert!(
        e.contains("a program for aarch64")
            && e.contains("nugget is Linux x86_64")
            && e.contains("nothing was sent")
            && e.contains("agent-swarm-x86_64-unknown-linux-musl"),
        "{e}"
    );
    assert!(refuse_other_machine(&elf(2, 1, 62), f, "n", "Linux", "aarch64").is_err());
    assert!(refuse_other_machine(&elf(1, 1, 3), f, "n", "Linux", "x86_64").is_err());
    assert!(refuse_other_machine(&elf(1, 1, 62), f, "n", "Linux", "x86_64").is_err());
}

/// A key given by mistake for the program is never sent; a program (ELF,
/// whatever its rodata holds) or a script is.
#[test]
fn a_key_is_never_sent_for_the_program() {
    let f = std::path::Path::new("/src/k");
    for head in [
        "-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXktdjE=\n",
        "\n  -----BEGIN RSA PRIVATE KEY-----\nProc-Type: 4,ENCRYPTED\n",
        "-----BEGIN CERTIFICATE-----\n",
        "PuTTY-User-Key-File-3: ssh-ed25519\n",
        "a note\n-----BEGIN EC PRIVATE KEY-----\n",
    ] {
        let e = refuse_key_file(head.as_bytes(), f).unwrap_err();
        assert_eq!(e, "/src/k is a key, not a program: nothing was sent");
    }
    let mut program = elf(2, 1, 62);
    program.extend_from_slice(b"-----BEGIN OPENSSH PRIVATE KEY-----");
    assert!(refuse_key_file(&program, f).is_ok());
    assert!(refuse_key_file(b"#!/bin/sh\necho hi\n", f).is_ok());
    assert!(refuse_key_file(b"", f).is_ok());
}

/// [`Careful`]'s refusal of an older version: why, the old file unchanged,
/// and how to do it anyway.
#[test]
fn an_older_version_refused_says_so() {
    let plat = Platform {
        kernel: "Linux".into(),
        machine: "x86_64".into(),
        home: "/h".into(),
        found: None,
    };
    let old = Present::File {
        sum: (1, 2),
        script: false,
        executable: true,
    };
    let f = Failure {
        older: Some(("0.0.8".into(), "0.0.9".into())),
        ..Failure::new(String::new())
    };
    let t = failure_text(
        "lab",
        &plat,
        "/h/bin/.as.tmp",
        "~/bin/as",
        &old,
        "/src/as",
        f,
        NewFile::Removed,
    );
    assert_eq!(
        t,
        "/src/as is agent-swarm 0.0.8, older than the 0.0.9 there, and is not put over it \
         (`agent-swarm host install lab` does that); the old file is unchanged; the new file \
         ~/bin/.as.tmp was removed"
    );
    // `host install` and `host update` refuse nothing of this
    assert_eq!(
        Careful::default(),
        Careful {
            only_agent_swarm: false,
            no_older: false
        }
    );
}

#[test]
fn the_version_answer() {
    let pretty = "{\n  \"name\": \"agent-swarm\",\n  \"version\": \"0.2.0\"\n}\n";
    assert_eq!(
        parse_version_json(pretty),
        Some(("agent-swarm".into(), "0.2.0".into()))
    );
    // a greeting before it, with braces of its own
    let noisy = format!("Welcome {{ friend }}\n{{not json\n{pretty}");
    assert_eq!(
        parse_version_json(&noisy),
        Some(("agent-swarm".into(), "0.2.0".into()))
    );
    assert_eq!(
        parse_version_json("{\"name\":\"other\",\"version\":\"1\"}"),
        Some(("other".into(), "1".into()))
    );
    for bad in [
        "",
        "agent-swarm 0.1.0\n",
        "{\"name\":\"agent-swarm\"}",
        "{",
        "x{\"name\":\"a\",\"version\":\"1\"}",
    ] {
        assert_eq!(parse_version_json(bad), None, "{bad:?}");
    }
    // hostile text is cleaned
    let (_, v) =
        parse_version_json("{\"name\":\"agent-swarm\",\"version\":\"1\\u001b[2J\"}").unwrap();
    assert!(!v.contains('\u{1b}'), "{v}");
}

#[test]
fn the_version_note_is_one_text() {
    assert_eq!(version_note(env!("CARGO_PKG_VERSION")), None);
    assert_eq!(
        version_note("0.0.9"),
        Some(format!(
            "it runs agent-swarm 0.0.9, this machine {}",
            env!("CARGO_PKG_VERSION")
        ))
    );
    assert!(!version_note("1\u{7}").unwrap().contains('\u{7}'));
}

#[test]
fn report_lines() {
    let mut r = Report::new("nugget");
    r.outcome = Outcome::Installed;
    r.path = Some("~/.local/bin/agent-swarm".into());
    r.version = Some("0.2.0".into());
    r.replaced = Some(false);
    assert_eq!(
        r.text(),
        "nugget: installed agent-swarm 0.2.0 at ~/.local/bin/agent-swarm (nothing was there before)"
    );
    r.replaced = Some(true);
    r.previous_version = Some("0.1.0".into());
    assert!(r.text().ends_with("(was 0.1.0)"), "{}", r.text());
    r.previous_version = None;
    for (unknown, said) in [
        (None, "(replaced a file whose version is not known)"),
        (
            Some(OldUnknown::NotAsked),
            "(replaced a file that was not executable; its version was not asked)",
        ),
        (
            Some(OldUnknown::NoAnswer),
            "(replaced a file that gave no version)",
        ),
        (
            Some(OldUnknown::NotAgentSwarm),
            "(replaced a file that did not answer as agent-swarm)",
        ),
    ] {
        r.previous_unknown = unknown;
        assert!(r.text().ends_with(said), "{unknown:?}: {}", r.text());
    }
    // not in --json: what is known there is `previous_version: null`
    let j = serde_json::to_value(&r).unwrap();
    assert!(j.get("previous_unknown").is_none(), "{j}");
    assert_eq!(j["previous_version"], serde_json::Value::Null);
    r.previous_unknown = None;
    r.bin_set = Some("~/.local/bin/agent-swarm".into());
    assert_eq!(
        r.text().lines().nth(1).unwrap(),
        "nugget: its shell does not find `agent-swarm` on its PATH; set [hosts.nugget] bin = \
         \"~/.local/bin/agent-swarm\""
    );
    r.bin_set = None;
    r.outcome = Outcome::Same;
    assert_eq!(
        r.text(),
        "nugget: already the same file at ~/.local/bin/agent-swarm (agent-swarm 0.2.0); nothing sent"
    );
    r.made_executable = true;
    assert_eq!(
        r.text(),
        "nugget: already the same file at ~/.local/bin/agent-swarm (agent-swarm 0.2.0); nothing \
         sent; made it executable (it was not)"
    );
    r.made_executable = false;
    r.outcome = Outcome::Skipped;
    assert!(
        r.text()
            .contains("skipped: agent-swarm is not installed there")
    );
    assert!(r.text().contains("`agent-swarm host install nugget`"));
    r.outcome = Outcome::Failed;
    r.error = Some("boom".into());
    assert_eq!(r.text(), "nugget: failed: boom");
    // a path from there with an escape is shown cleaned
    r.outcome = Outcome::Same;
    r.path = Some("/x\u{1b}[2J".into());
    assert!(!r.text().contains('\u{1b}'));
}

/// Set a file's modification time to 2020 (an old leftover).
fn make_old(p: &str) {
    let ok = Command::new("touch")
        .args(["-t", "202001010000", p])
        .status()
        .unwrap()
        .success();
    assert!(ok);
}

fn mode_of(p: &str) -> u32 {
    std::fs::symlink_metadata(p).unwrap().permissions().mode() & 0o777
}

/// The send script's arguments: the temporary file, the directory to
/// create first, the target's directory and name (for old leftovers), and
/// the checksum the file must have.
fn send_args(tmp: &str, create: &str, dir: &str, base: &str, sum: (u32, u64)) -> Vec<String> {
    vec![
        tmp.to_string(),
        create.to_string(),
        dir.to_string(),
        base.to_string(),
        sum.0.to_string(),
        sum.1.to_string(),
    ]
}

fn sh_send(args: &[String], stdin: &[u8]) -> (String, i32) {
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    sh(SEND_SCRIPT, &a, stdin)
}

/// I2: nothing is written through a name that exists (a link someone
/// planted there, or a file).
#[test]
fn the_send_script_writes_through_no_existing_name() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path().to_string_lossy().into_owned();
    let victim = format!("{d}/victim");
    std::fs::write(&victim, "precious\n").unwrap();
    let data = bytes(5000, 9);
    let tmp = format!("{d}/agent-swarm.agent-swarm-new.x1");
    std::os::unix::fs::symlink(&victim, &tmp).unwrap();
    let (_, rc) = sh_send(&send_args(&tmp, "", &d, "agent-swarm", cksum(&data)), &data);
    assert_ne!(rc, 0);
    assert_eq!(std::fs::read(&victim).unwrap(), b"precious\n");
    assert!(
        std::fs::symlink_metadata(&tmp)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    // a link to nowhere: not created through it either
    let dangling = format!("{d}/agent-swarm.agent-swarm-new.x2");
    let nowhere = format!("{d}/nowhere");
    std::os::unix::fs::symlink(&nowhere, &dangling).unwrap();
    let (_, rc) = sh_send(
        &send_args(&dangling, "", &d, "agent-swarm", cksum(&data)),
        &data,
    );
    assert_ne!(rc, 0);
    assert!(!std::path::Path::new(&nowhere).exists());
    // a file: left as it is
    let file = format!("{d}/agent-swarm.agent-swarm-new.x3");
    std::fs::write(&file, "other\n").unwrap();
    let (_, rc) = sh_send(
        &send_args(&file, "", &d, "agent-swarm", cksum(&data)),
        &data,
    );
    assert_ne!(rc, 0);
    assert_eq!(std::fs::read(&file).unwrap(), b"other\n");
}

/// A send cut off on this side (Ctrl-C, a lost connection): the input ends
/// early and nobody reads the answer any more. The partial file is removed
/// before the script writes anything (a write to the closed channel would
/// end it by SIGPIPE before its `rm`).
#[test]
fn a_send_cut_off_with_nobody_reading_leaves_no_partial_file() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path().to_string_lossy().into_owned();
    let data = bytes(20_000, 5);
    let tmp = format!("{d}/agent-swarm.agent-swarm-new.cut");
    let args = send_args(&tmp, "", &d, "agent-swarm", cksum(&data));
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(SEND_SCRIPT)
        .arg("agent-swarm")
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // the reader is gone at once
    drop(child.stdout.take());
    let mut pipe = child.stdin.take().unwrap();
    pipe.write_all(&data[..data.len() / 2]).unwrap();
    drop(pipe);
    let status = child.wait().unwrap();
    assert!(!status.success(), "{status:?}");
    assert!(
        !std::path::Path::new(&tmp).exists(),
        "a partial file was left ({status:?})"
    );
}

/// I2: the sent file is not executable (only this side makes it so, after
/// comparing its checksum), and a file that arrived cut off or changed is
/// removed there.
#[test]
fn a_sent_file_is_not_executable_and_a_partial_one_is_removed() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path().to_string_lossy().into_owned();
    let data = bytes(70_000, 4);
    let tmp = format!("{d}/agent-swarm.agent-swarm-new.a");
    let (out, rc) = sh_send(&send_args(&tmp, "", &d, "agent-swarm", cksum(&data)), &data);
    assert_eq!(rc, 0);
    assert_eq!(
        last(&marked(&out), "sum").and_then(parse_cksum),
        Some(cksum(&data))
    );
    assert_eq!(std::fs::read(&tmp).unwrap(), data);
    assert_eq!(mode_of(&tmp) & 0o111, 0, "not executable yet");
    // cut off: the checksum given is that of the whole file
    let tmp = format!("{d}/agent-swarm.agent-swarm-new.b");
    let (_, rc) = sh_send(
        &send_args(&tmp, "", &d, "agent-swarm", cksum(&data)),
        &data[..1000],
    );
    assert_ne!(rc, 0);
    assert!(!std::path::Path::new(&tmp).exists(), "removed there");
}

/// I2: leftovers of this target older than a day are removed; fresh ones,
/// other targets', links, directories and anything below are kept.
#[test]
fn the_send_script_removes_old_leftovers_only() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path().to_string_lossy().into_owned();
    let p = |n: &str| format!("{d}/{n}");
    let exists = |n: &str| std::fs::symlink_metadata(p(n)).is_ok();
    std::fs::write(p("agent-swarm.agent-swarm-new.old"), "x").unwrap();
    make_old(&p("agent-swarm.agent-swarm-new.old"));
    std::fs::write(p("agent-swarm.agent-swarm-new.fresh"), "x").unwrap();
    std::fs::write(p("other.agent-swarm-new.old"), "x").unwrap();
    make_old(&p("other.agent-swarm-new.old"));
    std::fs::write(p("agent-swarm.agent-swarm-new"), "x").unwrap();
    make_old(&p("agent-swarm.agent-swarm-new"));
    std::fs::create_dir(p("agent-swarm.agent-swarm-new.dir")).unwrap();
    std::fs::write(
        p("agent-swarm.agent-swarm-new.dir/agent-swarm.agent-swarm-new.in"),
        "x",
    )
    .unwrap();
    make_old(&p(
        "agent-swarm.agent-swarm-new.dir/agent-swarm.agent-swarm-new.in",
    ));
    make_old(&p("agent-swarm.agent-swarm-new.dir"));
    std::fs::create_dir(p("sub")).unwrap();
    std::fs::write(p("sub/agent-swarm.agent-swarm-new.deep"), "x").unwrap();
    make_old(&p("sub/agent-swarm.agent-swarm-new.deep"));
    std::os::unix::fs::symlink(
        p("other.agent-swarm-new.old"),
        p("agent-swarm.agent-swarm-new.link"),
    )
    .unwrap();
    let data = bytes(100, 1);
    let tmp = p("agent-swarm.agent-swarm-new.now");
    let (_, rc) = sh_send(&send_args(&tmp, "", &d, "agent-swarm", cksum(&data)), &data);
    assert_eq!(rc, 0);
    assert!(
        !exists("agent-swarm.agent-swarm-new.old"),
        "an old leftover goes"
    );
    for keep in [
        "agent-swarm.agent-swarm-new.fresh",
        "agent-swarm.agent-swarm-new.now",
        "other.agent-swarm-new.old",
        "agent-swarm.agent-swarm-new",
        "agent-swarm.agent-swarm-new.dir/agent-swarm.agent-swarm-new.in",
        "sub/agent-swarm.agent-swarm-new.deep",
        "agent-swarm.agent-swarm-new.link",
    ] {
        assert!(exists(keep), "{keep} is kept");
    }
}

#[test]
fn every_run_gets_a_new_file_name_of_its_own() {
    let a = temp_path("/h/.local/bin/agent-swarm");
    let b = temp_path("/h/.local/bin/agent-swarm");
    assert_ne!(a, b);
    for p in [&a, &b] {
        let rest = p
            .strip_prefix("/h/.local/bin/agent-swarm.agent-swarm-new.")
            .unwrap();
        assert!(
            !rest.is_empty()
                && rest
                    .chars()
                    .all(|c| c.is_ascii_hexdigit() || c.is_ascii_digit() || c == '-'),
            "{p}"
        );
    }
    // many, from several threads: all different
    let names: Vec<String> = std::thread::scope(|s| {
        let hs: Vec<_> = (0..4)
            .map(|_| s.spawn(|| (0..500).map(|_| temp_path("/x")).collect::<Vec<_>>()))
            .collect();
        hs.into_iter().flat_map(|h| h.join().unwrap()).collect()
    });
    let set: std::collections::HashSet<&String> = names.iter().collect();
    assert_eq!(set.len(), names.len());
    assert_eq!(split_path("/a/b/c"), ("/a/b", "c"));
    assert_eq!(split_path("/c"), ("/", "c"));
    assert_eq!(split_path("c"), (".", "c"));
}

/// I5: asking the file there for its version ends, whatever the file does,
/// and a program that does not end is killed there.
#[test]
fn asking_a_file_that_hangs_for_its_version_ends() {
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path().join("hangs");
    let pid_file = dir.path().join("pid");
    std::fs::write(
        &f,
        format!("echo $$ > \"{}\"\nexec sleep 20\n", pid_file.display()),
    )
    .unwrap();
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut tries = 0;
    let (out, rc, took) = loop {
        let t = std::time::Instant::now();
        let (out, rc) = sh(OLD_VERSION_SCRIPT, &[&f.to_string_lossy()], b"");
        // ETXTBSY while another test thread forks: it did not start
        tries += 1;
        if !pid_file.exists() && tries < 50 {
            std::thread::sleep(std::time::Duration::from_millis(20));
            continue;
        }
        break (out, rc, t.elapsed());
    };
    let pid = std::fs::read_to_string(&pid_file).unwrap();
    let pid = pid.trim();
    let alive = || {
        Command::new("kill")
            .args(["-0", pid])
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
    };
    let still_running = alive();
    if still_running {
        let _ = Command::new("kill").args(["-KILL", pid]).status();
    }
    assert_eq!(rc, 0);
    assert_eq!(parse_old_version(&out), Err(OldUnknown::NoAnswer));
    assert!(took < std::time::Duration::from_secs(6), "{took:?}");
    assert!(!still_running, "the program was killed there");
    // a missing file, or one that is not executable: no version, no failure
    for p in [dir.path().join("none"), dir.path().to_path_buf()] {
        let (out, rc) = sh(OLD_VERSION_SCRIPT, &[&p.to_string_lossy()], b"");
        assert_eq!(
            (rc, parse_old_version(&out)),
            (0, Err(OldUnknown::NoAnswer))
        );
    }
}

/// I4: the advice to use a static build only when the file is not a
/// program for that machine.
#[test]
fn why_a_new_file_did_not_run() {
    // exec format error, a missing loader, another answer: another build
    for (code, err) in [
        (Some(126), "sh: 1: ./x: Exec format error"),
        (Some(127), "./x: cannot execute: required file not found"),
        (Some(3), "stand-in: no such command"),
        (Some(0), ""),
    ] {
        assert!(
            matches!(
                why_not_run(code, "{\"name\":\"other\"}", err),
                RunCheckError::OtherMachine(_)
            ),
            "{code:?} {err}"
        );
    }
    // noexec or permissions
    let e = why_not_run(Some(126), "", "bash: line 1: /h/x: Permission denied");
    assert_eq!(
        e,
        RunCheckError::NoExec("exit 126: bash: line 1: /h/x: Permission denied".into())
    );
    // zsh as `sh` there says it in lower case
    assert!(
        matches!(
            why_not_run(Some(126), "", "sh:1: permission denied: /h/x"),
            RunCheckError::NoExec(_)
        ),
        "zsh's wording"
    );
    // the client ended by a signal: nothing known
    assert!(matches!(
        why_not_run(None, "", ""),
        RunCheckError::Unchecked(_)
    ));
    // hostile text is cleaned
    let RunCheckError::OtherMachine(t) = why_not_run(Some(1), "", "x\u{1b}[2J") else {
        panic!()
    };
    assert!(!t.contains('\u{1b}'), "{t}");
}

/// I6: what the refusal of a link or a script says.
#[test]
fn a_link_or_a_script_at_the_target_is_refused() {
    let e = refuse_link_or_script(
        &Present::Link("/nix/store/x\u{1b}/bin/agent-swarm".into()),
        "~/.local/bin/agent-swarm",
        "nugget",
    )
    .unwrap_err();
    assert!(
        e.starts_with("~/.local/bin/agent-swarm there is a symbolic link to /nix/store/x"),
        "{e}"
    );
    assert!(
        e.contains("nothing was changed") && e.contains("[hosts.nugget] bin"),
        "{e}"
    );
    assert!(!e.contains('\u{1b}'), "{e}");
    let script = Present::File {
        sum: (1, 2),
        script: true,
        executable: true,
    };
    let e = refuse_link_or_script(&script, "/opt/as", "n").unwrap_err();
    assert!(
        e.contains("/opt/as there is a script (it starts with `#!`)")
            && e.contains("nothing was changed")
            && e.contains("[hosts.n] bin"),
        "{e}"
    );
    for fine in [
        Present::Nothing,
        Present::File {
            sum: (1, 2),
            script: false,
            executable: false,
        },
    ] {
        assert!(refuse_link_or_script(&fine, "/x", "n").is_ok());
    }
}

/// Run the run-check script on `p` with `sh`, with `LC_ALL` and
/// `LANGUAGE` set outside to a translated locale: its stdout, stderr and
/// exit. A start that met ETXTBSY (another test thread forked while the
/// file was open for writing) is tried again.
fn run_check_here(p: &str) -> (String, String, i32) {
    for _ in 0..200 {
        let out = Command::new("sh")
            .args(["-c", RUN_CHECK_SCRIPT, "agent-swarm", p])
            .env("LC_ALL", "de_DE.UTF-8")
            .env("LANGUAGE", "de")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        if !err.contains("busy") {
            return (
                String::from_utf8_lossy(&out.stdout).into_owned(),
                err,
                out.status.code().unwrap_or(-1),
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("{p} stayed busy");
}

/// J1: the run check is `sh`'s, in the C locale: a file that may not be
/// executed is 126 with "Permission denied" (the noexec case), a program
/// for another machine is not. The C locale is shown by the program run
/// itself (it prints its `LC_ALL`), so the check needs no translated
/// locale installed here.
#[test]
fn the_run_check_speaks_sh_in_the_c_locale() {
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path().join("f");
    let p = f.to_string_lossy().into_owned();
    // the program runs in the C locale, whatever the locale outside
    std::fs::write(&f, "#!/bin/sh\necho \"$LC_ALL $1 $2\"\n").unwrap();
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755)).unwrap();
    let (out, err, rc) = run_check_here(&p);
    assert_eq!((out.as_str(), rc), ("C version --json\n", 0), "{err}");
    // a file that may not be executed: 126, "Permission denied"
    std::fs::write(&f, "echo hi\n").unwrap();
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).unwrap();
    let (_, err, rc) = run_check_here(&p);
    assert_eq!(rc, 126, "{err}");
    assert!(
        matches!(why_not_run(Some(126), "", &err), RunCheckError::NoExec(_)),
        "{err}"
    );
    // an ELF program for another machine type: not the noexec case
    let mut other = vec![0x7f, b'E', b'L', b'F', 2, 1, 1, 0];
    other.resize(16, 0);
    other.extend_from_slice(&[2, 0]);
    let em: u16 = if cfg!(target_arch = "aarch64") {
        62
    } else {
        183
    };
    other.extend_from_slice(&em.to_le_bytes());
    other.resize(4096, 0);
    std::fs::write(&f, &other).unwrap();
    std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755)).unwrap();
    let (_, err, rc) = run_check_here(&p);
    assert!(
        matches!(
            why_not_run(Some(rc), "", &err),
            RunCheckError::OtherMachine(_)
        ),
        "{rc} {err}"
    );
}

/// J3: what the look after a failed rename call sees.
#[test]
fn the_look_after_a_failed_rename() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path().to_string_lossy().into_owned();
    let (tmp, target) = (format!("{d}/t.new"), format!("{d}/t"));
    let (out, rc) = sh(LOOK_SCRIPT, &[&tmp, &target], b"");
    assert_eq!((rc, parse_look(&out)), (0, (false, None)));
    std::fs::write(&tmp, "new").unwrap();
    std::fs::write(&target, "old").unwrap();
    let (out, _) = sh(LOOK_SCRIPT, &[&tmp, &target], b"");
    assert_eq!(parse_look(&out), (true, Some(cksum(b"old"))));
    std::fs::rename(&tmp, &target).unwrap();
    let (out, _) = sh(LOOK_SCRIPT, &[&tmp, &target], b"");
    assert_eq!(parse_look(&out), (false, Some(cksum(b"new"))));
}

/// The table is built at compile time (a `const fn`), so a coverage run
/// never sees it run: its known entries (the CRC-32 of POSIX `cksum`,
/// polynomial 0x04C11DB7, most significant bit first) pin it here.
#[test]
fn the_cksum_table_is_the_posix_crc_table() {
    assert_eq!(cksum_table(), CKSUM_TABLE);
    assert_eq!(CKSUM_TABLE[0], 0);
    assert_eq!(CKSUM_TABLE[1], 0x04C1_1DB7);
    assert_eq!(CKSUM_TABLE[2], 0x0982_3B6E);
    assert_eq!(CKSUM_TABLE[128], 0x690C_E0EE);
    assert_eq!(CKSUM_TABLE[255], 0xB1F7_40B4);
}

/// The length goes into the checksum in as many bytes as it needs: the
/// edges where it needs a fourth byte, against the `cksum` program.
#[test]
fn cksum_of_a_length_that_needs_four_bytes() {
    for n in [16_777_215, 16_777_216] {
        let d = bytes(n, 11);
        assert_eq!(cksum(&d), system_cksum(&d), "{n} bytes");
    }
}

#[test]
fn every_named_machine_type_has_its_name() {
    for (class, machine, name) in [
        (1, 3, "x86 (32-bit)"),
        (2, 62, "x86_64"),
        (1, 62, "x86_64 (32-bit x32)"),
        (1, 40, "arm (32-bit)"),
        (2, 183, "aarch64"),
        (1, 183, "aarch64 (32-bit ILP32)"),
        (2, 243, "riscv64"),
        (1, 243, "ELF machine 243"),
        (1, 8, "mips"),
        (1, 20, "powerpc"),
        (2, 21, "powerpc64"),
        (2, 22, "s390x"),
    ] {
        let id = elf_id(&elf(class, 1, machine)).unwrap();
        assert_eq!(elf_machine_name(id), name, "{class} {machine}");
    }
}

/// Answers that are empty, cut off, or wrapped in a login shell's text.
#[test]
fn answers_with_rubbish_around_the_marked_lines() {
    let m = MARKER;
    // a line cut off before its value, a marker inside other text, CRLF
    assert_eq!(marked(&format!("{m}kernel")), vec![("kernel", "")]);
    assert_eq!(
        marked(&format!("motd{m}home /h/x y \r\nbye\n")),
        vec![("home", "/h/x y")]
    );
    assert!(marked("").is_empty());
    assert!(marked("@agent-swarm-install@kernel Linux\n").is_empty());
    // the last value counts (a greeting that repeats the marker earlier)
    let out = format!("{m}kernel Fake\n{m}kernel Linux\n{m}machine x86_64\n");
    assert_eq!(parse_probe(&out).unwrap().kernel, "Linux");
    // cut off after the kernel
    let e = parse_probe(&format!("{m}kernel Linux\n{m}mach")).unwrap_err();
    assert!(e.contains("no answer"), "{e}");
    // a very long answer is shortened in the message
    let e = parse_probe(&"x".repeat(1000)).unwrap_err();
    assert!(e.contains('…') && e.len() < 400, "{e}");
    // the look: rubbish, nothing, half a checksum
    assert_eq!(parse_look("Welcome\n"), (false, None));
    assert_eq!(parse_look(&format!("{m}tmp\n{m}sum 12\n")), (true, None));
    assert_eq!(
        parse_look(&format!("hi {m}sum 1 2\n")),
        (false, Some((1, 2)))
    );
    // the state: a link whose `ls -ld` line does not hold the path
    assert_eq!(
        parse_present(&format!("{m}link weird text\n"), "/x"),
        Ok(Present::Link("weird text".into()))
    );
}

fn output(code: Option<i32>, stdout: &str, stderr: &str) -> crate::core::ssh::Output {
    crate::core::ssh::Output {
        stdout: stdout.into(),
        stderr: stderr.into(),
        code,
    }
}

/// Every exit of the send script, and answers it never gives (a login
/// shell's rubbish, a lost line), as the report says them.
#[test]
fn what_each_answer_of_the_send_says() {
    let m = MARKER;
    let sum = (123, 456);
    let tmp = "/h/as.agent-swarm-new.1-ab";
    let read =
        |code, stdout: &str, stderr: &str| read_send(&output(code, stdout, stderr), tmp, sum);
    // whole, with a greeting before it
    assert_eq!(read(Some(0), &format!("hi\n{m}sum 123 456\n"), ""), Ok(()));
    // changed or cut off: exit 4, or a 0 whose sum is not ours
    for code in [Some(0), Some(SEND_CHANGED)] {
        let f = read(code, &format!("{m}sum 9 45\n"), "").unwrap_err();
        assert_eq!(
            f.why,
            "the file arrived changed or cut off (checksum there 9 45, here 123 456)"
        );
        assert!(!f.not_ours && !f.unsent && !f.maybe_replaced);
    }
    // 0 without a checksum: rubbish around it is shown cleaned
    let f = read(Some(0), "Welcome \u{1b}[2J\n", "").unwrap_err();
    assert!(
        f.why
            .starts_with("no checksum of the sent file from there (got "),
        "{}",
        f.why
    );
    assert!(!f.why.contains('\u{1b}'), "{}", f.why);
    // 3 with its marker: the name was taken, left alone
    let f = read(Some(SEND_EXISTS), &format!("{m}exists\n"), "").unwrap_err();
    assert!(f.not_ours);
    assert!(
        f.why.contains(&format!("something named {tmp} is there")),
        "{}",
        f.why
    );
    // 3 without the marker (something else's 3), 4 without a sum, 1, a
    // signal: a plain failure, the file to be removed
    for (code, stdout, stderr, want) in [
        (
            Some(3),
            "",
            "",
            "writing the new file failed there (exit 3)",
        ),
        (
            Some(4),
            "",
            "",
            "writing the new file failed there (exit 4)",
        ),
        (
            Some(1),
            "",
            "mkdir: Permission denied\n",
            "writing the new file failed there (exit 1): mkdir: Permission denied",
        ),
        (
            None,
            "",
            "",
            "writing the new file failed there (exit by a signal)",
        ),
    ] {
        let f = read(code, stdout, stderr).unwrap_err();
        assert_eq!(f.why, want, "{code:?}");
        assert!(!f.not_ours, "{code:?}");
    }
}

/// The failure message: why, the state of the old file, what became of the
/// new one, for every combination that can happen.
#[test]
fn what_a_failed_install_says() {
    let plat = Platform {
        kernel: "Linux".into(),
        machine: "x86_64".into(),
        home: "/h".into(),
        found: None,
    };
    let tmp = "/h/bin/as.agent-swarm-new.1-ab";
    let old = Present::File {
        sum: (1, 2),
        script: false,
        executable: true,
    };
    let text = |f: Failure, present: &Present, nf: NewFile| {
        failure_text("box", &plat, tmp, "~/bin/as", present, "/src/as", f, nf)
    };
    let plain = || Failure::new("boom".into());
    // what became of the new file
    for (nf, said) in [
        (
            NewFile::NotOurs,
            "~/bin/as.agent-swarm-new.1-ab there was left as it was",
        ),
        (NewFile::Unsent, "nothing was sent"),
        (
            NewFile::Removed,
            "the new file ~/bin/as.agent-swarm-new.1-ab was removed",
        ),
        (NewFile::NoneLeft, "no new file was left"),
        (
            NewFile::MaybeLeft("x failed".into()),
            "the new file may be left at ~/bin/as.agent-swarm-new.1-ab (removing it failed: \
             x failed)",
        ),
    ] {
        assert_eq!(
            text(plain(), &old, nf),
            format!("boom; the old file is unchanged; {said}")
        );
    }
    assert_eq!(
        text(plain(), &Present::Nothing, NewFile::Removed),
        "boom; nothing was installed; the new file ~/bin/as.agent-swarm-new.1-ab was removed"
    );
    // the rename's call failed: not known, unless the new file was
    // removed now (then no rename can follow)
    let unknown = "whether ~/bin/as was replaced is not known (run the command again to see)";
    let maybe = || Failure {
        maybe_replaced: true,
        ..plain()
    };
    let unsettled = || Failure {
        rename_unsettled: true,
        ..plain()
    };
    for nf in [NewFile::Removed, NewFile::NoneLeft] {
        assert!(text(maybe(), &old, nf).contains(unknown));
    }
    assert!(text(unsettled(), &old, NewFile::NoneLeft).contains(unknown));
    assert!(text(unsettled(), &old, NewFile::MaybeLeft("e".into())).contains(unknown));
    assert!(text(unsettled(), &old, NewFile::Removed).contains("the old file is unchanged"));
    assert!(
        text(unsettled(), &Present::Nothing, NewFile::Removed).contains("nothing was installed")
    );
    // why the run check failed
    let check = |c: RunCheckError| Failure {
        check: Some(c),
        ..Failure::new(String::new())
    };
    let t = text(
        check(RunCheckError::OtherMachine(
            "exit 126: Exec format error".into(),
        )),
        &old,
        NewFile::Removed,
    );
    assert!(
        t.starts_with(
            "/src/as does not run on box (exit 126: Exec format error); use a static build \
             (agent-swarm-x86_64-unknown-linux-musl) with --from; "
        ),
        "{t}"
    );
    let other = Platform {
        machine: "riscv64".into(),
        ..plat.clone()
    };
    let t = failure_text(
        "box",
        &other,
        tmp,
        "~/bin/as",
        &old,
        "/src/as",
        check(RunCheckError::OtherMachine("e".into())),
        NewFile::Removed,
    );
    assert!(
        t.contains("use a build for that machine with --from;"),
        "{t}"
    );
    let t = text(
        check(RunCheckError::NoExec("e".into())),
        &old,
        NewFile::Removed,
    );
    assert!(
        t.starts_with("the new file cannot be executed in that directory on box")
            && !t.contains("static"),
        "{t}"
    );
    let t = text(
        check(RunCheckError::Unchecked("timed out".into())),
        &old,
        NewFile::Removed,
    );
    assert!(
        t.starts_with("the check could not be made whether /src/as runs on box: timed out; "),
        "{t}"
    );
}
