#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::ffi::OsString;
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::ExitStatus;

use proptest::prelude::*;

use super::*;

fn os(v: &[&str]) -> Vec<OsString> {
    std::iter::once("agent-swarm")
        .chain(v.iter().copied())
        .map(OsString::from)
        .collect()
}

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

fn split(v: &[&str]) -> Option<Forward> {
    pre_parse(&os(v))
}

fn fwd(host: &str, json: bool, group: Option<&str>, rest: &[&str]) -> Forward {
    Forward {
        host: host.into(),
        json,
        group: group.map(str::to_string),
        help: false,
        version: false,
        rest: rest.iter().map(OsString::from).collect(),
    }
}

#[test]
fn the_split_takes_top_level_options_and_the_rest_verbatim() {
    assert_eq!(
        split(&["-H", "nugget", "list", "--json"]),
        Some(fwd("nugget", false, None, &["list", "--json"]))
    );
    assert_eq!(
        split(&["--json", "-H", "nugget", "list"]),
        Some(fwd("nugget", true, None, &["list"]))
    );
    assert_eq!(
        split(&["-H", "nugget", "--json", "-g", "work", "list"]),
        Some(fwd("nugget", true, Some("work"), &["list"]))
    );
    assert_eq!(
        split(&["--host=nugget", "list"]),
        Some(fwd("nugget", false, None, &["list"]))
    );
    assert_eq!(
        split(&["-Hnugget", "list"]),
        Some(fwd("nugget", false, None, &["list"]))
    );
    assert_eq!(
        split(&["--host", "nugget", "--", "list"]),
        Some(fwd("nugget", false, None, &["list"]))
    );
    // everything after the subcommand is verbatim, -H and --json included
    let tail = [
        "session",
        "send",
        "-H",
        "x",
        "--json",
        "-g",
        "--message-file",
        "--",
        "-",
    ];
    let mut v = vec!["-H", "n"];
    v.extend(tail);
    assert_eq!(split(&v), Some(fwd("n", false, None, &tail)));
    // attached values
    assert_eq!(
        split(&["-gwork", "-H=n", "list"]),
        Some(fwd("n", false, Some("work"), &["list"]))
    );
    // help and version are passed along like --json
    for (h, help) in [
        ("--help", true),
        ("-h", true),
        ("--version", false),
        ("-V", false),
    ] {
        let f = split(&["-H", "n", h]).unwrap();
        assert_eq!((f.help, f.version, f.rest.len()), (help, !help, 0), "{h}");
        let p = plan(&f).unwrap();
        assert_eq!(p.args, [if help { "--help" } else { "--version" }], "{h}");
        assert_eq!(p.wants, Wants::Nothing);
    }
    let f = split(&["--json", "-H", "n", "--help", "session", "attach", "x"]).unwrap();
    let p = plan(&f).unwrap();
    assert_eq!(
        p.args,
        strings(&["--json", "--help", "session", "attach", "x"])
    );
    assert_eq!(p.wants, Wants::Nothing);
    // `-` is a word, not an option
    assert_eq!(
        split(&["-H", "n", "-"]),
        Some(fwd("n", false, None, &["-"]))
    );
    // no command at all
    assert_eq!(split(&["-H", "n"]), Some(fwd("n", false, None, &[])));
}

#[test]
fn without_h_before_the_subcommand_the_normal_parser_decides() {
    for v in [
        &[][..],
        &["list"],
        &["--json", "list"],
        &["-g", "work"],
        &["list", "-H", "x"],
        &["session", "send", "x", "-H"],
        &["--help"],
        &["--version"],
        &["nosuchcommand", "-H", "x"],
        // hook is never looked at, whatever follows
        &["hook", "-H", "x", "Stop"],
        &["hook"],
        // the top-level options do not parse: the normal parser reports it
        &["-H"],
        &["-H", "a", "-H", "b", "list"],
        &["-g"],
        &["--json", "--json", "-H", "x", "list"],
        // an option this version does not know before the subcommand
        &["-H", "x", "--bogus", "list"],
    ] {
        assert_eq!(split(v), None, "{v:?}");
    }
    // `hook` as the other machine's command is split (and refused later)
    assert!(split(&["-H", "n", "hook", "Stop"]).is_some());
}

#[test]
fn non_utf8_arguments_are_split_but_refused() {
    use std::os::unix::ffi::OsStringExt;
    let mut raw = os(&["-H", "n", "session", "send", "x"]);
    raw.push(OsString::from_vec(vec![0xff, b'a']));
    let f = pre_parse(&raw).unwrap();
    assert_eq!(f.rest.len(), 4);
    assert!(matches!(plan(&f), Err(Stop::Usage(m)) if m.contains("UTF-8")));
}

#[test]
fn refused_commands_and_options() {
    let ok = |v: &[&str]| check_rest("n", &strings(v), false).unwrap();
    let usage = |v: &[&str], needle: &str| match check_rest("n", &strings(v), false) {
        Err(Stop::Usage(m)) => assert!(m.contains(needle), "{v:?}: {m}"),
        r => panic!("{v:?}: {r:?}"),
    };
    usage(&[], "-H needs a command");
    usage(&[], "agent-swarm -H n list");
    usage(&["host", "list"], "host cannot run with -H");
    usage(&["completion", "bash"], "completion cannot run with -H");
    usage(&["hook", "Stop"], "hook cannot run with -H");
    usage(&["api", "snapshot"], "api cannot run with -H");
    // (only after `--`: `-H n -- --bogus`)
    usage(&["--bogus", "list"], "unexpected option '--bogus'");
    usage(&["-x"], "unexpected option");
    check_rest("n", &[], true).unwrap();
    ok(&["list"]);
    ok(&["ls"]);
    ok(&["-"]);
    ok(&["help", "host"]);
    ok(&["hosts"]);
    // a command this version does not know may exist there
    ok(&["newer-command", "--flag"]);
}

#[test]
fn a_terminal_only_for_attach_and_a_recover_that_asks() {
    let w = |v: &[&str]| wants(&strings(v));
    assert_eq!(w(&["session", "attach", "x"]), Wants::Attach);
    assert_eq!(w(&["session", "attach", "x", "--no-start"]), Wants::Attach);
    assert_eq!(w(&["recover"]), Wants::Prompt);
    assert_eq!(w(&["recover", "-g", "work", "-n", "2"]), Wants::Prompt);
    assert_eq!(w(&["recover", "--yes"]), Wants::Nothing);
    assert_eq!(w(&["recover", "-y"]), Wants::Nothing);
    assert_eq!(w(&["recover", "--dry-run"]), Wants::Nothing);
    for v in [
        &["list"][..],
        &["session", "send", "x", "attach"],
        &["session", "output", "x"],
        &["launch", "/p", "-t", "recover"],
        &["--help"],
        &[],
        &["session", "newer", "attach"],
    ] {
        assert_eq!(w(v), Wants::Nothing, "{v:?}");
    }
    // a command line this version cannot parse: by its words
    assert_eq!(
        w(&["session", "attach", "x", "--newer-flag"]),
        Wants::Attach
    );
    assert_eq!(w(&["recover", "--newer-flag"]), Wants::Prompt);
    assert_eq!(w(&["recover", "--newer-flag", "--yes"]), Wants::Nothing);
}

#[test]
fn message_file_is_rewritten_to_stdin_by_the_real_parser() {
    let rw = |v: &[&str]| message_file_rewrite(&strings(v));
    assert_eq!(
        rw(&["session", "send", "x", "--message-file", "notes.txt"]),
        Some((
            PathBuf::from("notes.txt"),
            strings(&["session", "send", "x", "--message-file", "-"])
        ))
    );
    assert_eq!(
        rw(&["session", "send", "x", "--message-file=/tmp/a b"]),
        Some((
            PathBuf::from("/tmp/a b"),
            strings(&["session", "send", "x", "--message-file=-"])
        ))
    );
    // launch, with the file name also used as its path, title and group:
    // only the option's value is replaced
    assert_eq!(
        rw(&[
            "launch",
            "notes.txt",
            "-t",
            "notes.txt",
            "--message-file",
            "notes.txt",
            "-g",
            "notes.txt"
        ]),
        Some((
            PathBuf::from("notes.txt"),
            strings(&[
                "launch",
                "notes.txt",
                "-t",
                "notes.txt",
                "--message-file",
                "-",
                "-g",
                "notes.txt"
            ])
        ))
    );
    // a session target that ends with the file name is not it
    assert_eq!(
        rw(&["session", "send", "my-f", "--message-file", "f"]),
        Some((
            PathBuf::from("f"),
            strings(&["session", "send", "my-f", "--message-file", "-"])
        ))
    );
    // nothing to rewrite
    for v in [
        &["session", "send", "x", "--message-file", "-"][..],
        &["session", "send", "x", "hello"],
        // a message that reads like the option is a message
        &["launch", "/p", "-m", "--message-file"],
        &["session", "send", "x", "--", "--message-file"],
        &["list"],
        &[],
        // not this version's command line: passed on unchanged
        &["session", "send", "x", "--message-file", "f", "--newer"],
        &["session", "send", "x", "hi", "--message-file", "f"],
        &["newer", "--message-file", "f"],
        // the option of another command is not ours to read
        &["add", "/p", "--message-file", "f"],
    ] {
        assert_eq!(rw(v), None, "{v:?}");
    }
}

#[test]
fn the_plan_puts_top_level_options_first() {
    let p = plan(&fwd("n", true, Some("w"), &["list", "--all"])).unwrap();
    assert_eq!(p.args, strings(&["--json", "-g", "w", "list", "--all"]));
    assert_eq!((p.wants, p.stdin_file), (Wants::Nothing, None));
    let p = plan(&fwd(
        "n",
        false,
        None,
        &["launch", "~/code/api", "--message-file", "m.md"],
    ))
    .unwrap();
    assert_eq!(
        p.args,
        strings(&["launch", "~/code/api", "--message-file", "-"])
    );
    assert_eq!(p.stdin_file, Some(PathBuf::from("m.md")));
    let p = plan(&fwd("n", false, None, &["session", "attach", "g"])).unwrap();
    assert_eq!(p.wants, Wants::Attach);
    assert!(matches!(
        plan(&fwd("n", true, None, &[])),
        Err(Stop::Usage(_))
    ));
    assert!(matches!(
        plan(&fwd("n", false, None, &["host", "list"])),
        Err(Stop::Usage(_))
    ));
}

#[test]
fn the_remote_line_wraps_the_command_in_sh() {
    let args = strings(&["launch", "~/code/api", "-m", "it's \"done\" $HOME"]);
    let line = remote_line("~/bin/agent-swarm", &args, false);
    assert_eq!(
        line,
        "sh -c '\"$@\"; exit $?' agent-swarm \"$HOME\"/bin/agent-swarm launch '~/code/api' -m \
         'it'\\''s \"done\" $HOME'"
    );
    let attach = remote_line("agent-swarm", &strings(&["session", "attach", "g"]), true);
    assert_eq!(
        attach,
        "sh -c 'infocmp \"$TERM\" >/dev/null 2>&1 || export TERM=xterm-256color; \"$@\"; exit $?' \
         agent-swarm agent-swarm session attach g"
    );
    // the scripts read the same in fish: no quote or backslash inside
    for s in [RUN_SCRIPT, ATTACH_SCRIPT] {
        assert!(!s.contains('\'') && !s.contains('\\'), "{s}");
    }
}

/// Run `line` the way a login shell given it by ssh would (`sh -c`).
fn run_sh(line: &str, env: &[(&str, &str)]) -> std::process::Output {
    let mut c = std::process::Command::new("/bin/sh");
    c.arg("-c").arg(line).stdin(std::process::Stdio::null());
    for (k, v) in env {
        c.env(k, v);
    }
    c.output().unwrap()
}

#[test]
fn the_wrappers_pass_arguments_and_exit_statuses_through() {
    let dir = tempfile::tempdir().unwrap();
    let prog = dir.path().join("prog");
    std::fs::write(
        &prog,
        "#!/bin/sh\nprintf '[%s]' \"$@\"; echo \" TERM=$TERM\"\n\
         [ \"$1\" = kill ] && kill -TERM $$\nexit \"${EXIT:-0}\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&prog, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let bin = prog.to_string_lossy().into_owned();
    // (a freshly written script can be busy for a moment: ETXTBSY)
    let mut tries = 0;
    while run_sh(&format!("'{bin}' probe"), &[]).status.code() == Some(126) && tries < 200 {
        tries += 1;
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let args = strings(&["a b", "it's", "", "$HOME", "--x"]);
    let o = run_sh(&remote_line(&bin, &args, false), &[("EXIT", "7")]);
    assert_eq!(o.status.code(), Some(7));
    assert!(
        String::from_utf8_lossy(&o.stdout).starts_with("[a b][it's][][$HOME][--x]"),
        "{o:?}"
    );
    // ended by a signal there: 128 + the signal, as a shell reports it
    let o = run_sh(&remote_line(&bin, &strings(&["kill"]), false), &[]);
    assert_eq!(o.status.code(), Some(128 + 15), "{o:?}");
    // missing program: 127
    let o = run_sh(&remote_line("/nonexistent/agent-swarm", &[], false), &[]);
    assert_eq!(o.status.code(), Some(127));
    // attach: an unknown TERM falls back, a known one stays
    let attach = remote_line(&bin, &strings(&["x"]), true);
    let o = run_sh(&attach, &[("TERM", "no-such-terminal-agent-swarm")]);
    assert!(
        String::from_utf8_lossy(&o.stdout).contains("TERM=xterm-256color"),
        "{o:?}"
    );
    if run_sh("infocmp vt100", &[]).status.success() {
        let o = run_sh(&attach, &[("TERM", "vt100")]);
        assert!(
            String::from_utf8_lossy(&o.stdout).contains("TERM=vt100"),
            "{o:?}"
        );
    }
    // no infocmp at all: the fallback too
    let only_sh = dir.path().join("only-sh");
    std::fs::create_dir(&only_sh).unwrap();
    std::os::unix::fs::symlink("/bin/sh", only_sh.join("sh")).unwrap();
    let o = run_sh(
        &format!("PATH='{}'; export PATH; {attach}", only_sh.display()),
        &[("TERM", "vt100")],
    );
    assert!(
        String::from_utf8_lossy(&o.stdout).contains("TERM=xterm-256color"),
        "{o:?}"
    );
}

#[test]
fn exit_codes_map_like_a_shell() {
    assert_eq!(exit_code(ExitStatus::from_raw(0)), 0);
    assert_eq!(exit_code(ExitStatus::from_raw(7 << 8)), 7);
    assert_eq!(exit_code(ExitStatus::from_raw(255 << 8)), 255);
    // killed by SIGINT / SIGKILL
    assert_eq!(exit_code(ExitStatus::from_raw(2)), 130);
    assert_eq!(exit_code(ExitStatus::from_raw(9)), 137);
    assert_eq!(Stop::Usage(String::new()).code(), 2);
    assert_eq!(Stop::Local(String::new()).code(), 1);
    assert_eq!(Stop::Unreached(String::new()).code(), 255);
}

/// A word of a command line: options, values that look like options,
/// subcommand names, odd text.
fn word() -> impl Strategy<Value = String> {
    prop_oneof![
        Just("-H".to_string()),
        Just("--host".to_string()),
        Just("--json".to_string()),
        Just("-g".to_string()),
        Just("--".to_string()),
        Just("--help".to_string()),
        Just("-V".to_string()),
        Just("--message-file".to_string()),
        Just("list".to_string()),
        Just("hook".to_string()),
        "[a-z]{1,8}",
        "-{0,2}[a-zA-Z=~/ ]{0,10}",
        ".{0,12}",
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(400))]

    /// `[top-level options] -H <name> [top-level options] <command>
    /// rest...` splits into exactly those options and `<command>
    /// rest...`, and the plan sends the options first, then the rest
    /// verbatim.
    #[test]
    fn the_split_recovers_the_command_verbatim(
        json in any::<bool>(),
        options_first in any::<bool>(),
        group in proptest::option::of("[a-z][a-z ]{0,6}"),
        host in "[a-zA-Z0-9_][a-zA-Z0-9_-]{0,10}",
        long in any::<bool>(),
        command in "[a-z][a-z-]{0,10}",
        rest in proptest::collection::vec(word(), 0..8),
    ) {
        let mut opts: Vec<String> = Vec::new();
        if json {
            opts.push("--json".into());
        }
        if let Some(g) = &group {
            opts.push("-g".into());
            opts.push(g.clone());
        }
        let h = vec![if long { "--host" } else { "-H" }.to_string(), host.clone()];
        let mut v: Vec<String> = Vec::new();
        if options_first {
            v.extend(opts);
            v.extend(h);
        } else {
            v.extend(h);
            v.extend(opts);
        }
        v.push(command.clone());
        v.extend(rest.iter().cloned());
        let raw: Vec<OsString> = std::iter::once("agent-swarm".to_string())
            .chain(v)
            .map(OsString::from)
            .collect();
        let got = pre_parse(&raw).expect("split");
        prop_assert_eq!(&got.host, &host);
        prop_assert_eq!(got.json, json);
        prop_assert_eq!(&got.group, &group);
        let mut want = vec![OsString::from(&command)];
        want.extend(rest.iter().map(OsString::from));
        prop_assert_eq!(&got.rest, &want);
        if let Ok(p) = plan(&got) {
            if p.stdin_file.is_none() {
                let mut args = got.prefix();
                args.push(command.clone());
                args.extend(rest.iter().cloned());
                prop_assert_eq!(p.args, args);
            }
        }
    }

    /// A command line that starts with a subcommand is never split: the
    /// normal parser decides, as it did before `-H` existed.
    #[test]
    fn a_command_line_without_a_leading_h_is_left_alone(
        command in "[a-z][a-z-]{0,10}",
        rest in proptest::collection::vec(word(), 0..8),
    ) {
        let raw: Vec<OsString> = std::iter::once("agent-swarm".to_string())
            .chain(std::iter::once(command))
            .chain(rest)
            .map(OsString::from)
            .collect();
        prop_assert_eq!(pre_parse(&raw), None);
    }
}

#[test]
fn stdin_only_for_commands_that_read_it() {
    let reads = |v: &[&str]| plan(&fwd("n", false, None, v)).unwrap().reads_stdin;
    for v in [
        &["session", "send", "g", "--message-file", "-"][..],
        &["session", "send", "g", "--message-file=-"],
        &["launch", "~/code", "--message-file", "-"],
        // not understood here (a newer agent-swarm there): `-` may be stdin
        &["future-command", "-"],
        &["session", "frobnicate", "g", "--from=-"],
    ] {
        assert!(reads(v), "{v:?}");
    }
    for v in [
        &["list"][..],
        &["session", "stop", "g"],
        &["session", "show", "-"],
        &["session", "send", "g", "-"],
        &["recover"],
        &["session", "attach", "g"],
        // a local file is sent on a pipe of its own
        &["session", "send", "g", "--message-file", "m.txt"],
        &["future-command", "--x=-y"],
        // understood here: a message that reads `--new-option=-`
        &["session", "send", "g", "--new-option=-"],
    ] {
        assert!(!reads(v), "{v:?}");
    }
    let p = plan(&Forward {
        help: true,
        ..fwd(
            "n",
            false,
            None,
            &["session", "send", "g", "--message-file", "-"],
        )
    })
    .unwrap();
    assert!(
        !p.reads_stdin,
        "--help first: the other machine only prints that"
    );
}
